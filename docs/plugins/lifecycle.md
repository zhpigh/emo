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
| `list` | Revalidates every installed manifest and executable; one corrupt package fails the listing rather than being silently ignored. A package that is intact but out of range for the running core is still listed, and is marked `incompatible-with-this-core` |
| `info` | Revalidates one package and prints its manifest plus effective enabled state. An out-of-range package is reported with `core_compatible: false` |
| `install <local-dir>` | Copies only `plugin.json` and the declared entrypoint into a staging directory, revalidates, then atomically renames; installs disabled. A package whose range excludes the running core is rejected |
| `enable <id>` | Requires the daemon lock, proving the daemon and its plugin children are stopped; creates the enabled marker. An out-of-range package is rejected, because enabling revalidates the manifest |
| `disable <id>` | Requires the daemon lock, proving the daemon and its plugin children are stopped; removes a regular enabled marker, or quarantines a malformed marker without deleting its contents. This does not revalidate the manifest, so it also works for an out-of-range package |
| `remove <id>` | Requires a disabled plugin and the daemon lock, then removes the package directory. This does not revalidate the manifest, so it also works for an out-of-range package once disabled |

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

## Upgrading the core with packages already installed

An installed package keeps the manifest it was built with. Upgrading the core
binaries does not rewrite it, so a package whose `core_compatibility` range
excludes the new core version stays out of range after the upgrade.

An out-of-range package is well formed, so the host keeps it installed and
visible rather than treating it as corrupt:

- It is **not loaded**. It never becomes an available channel, no child process
  is spawned for it, and it is not planned against as a Harness plugin.
- It **does not block daemon startup**. The daemon skips it and starts with the
  remaining channels.
- It **cannot be enabled**. `emo plugin enable <id>` revalidates the manifest
  and is rejected for an out-of-range package.
- It **is visible**. `emo plugin list` shows it marked
  `incompatible-with-this-core`, and `emo plugin info <id>` reports
  `core_compatible: false`.

The recovery path uses the two commands that do not revalidate the manifest:

```sh
emo-daemon stop
emo plugin disable <id>     # works: disable does not revalidate the manifest
emo plugin remove <id>      # works: remove requires the package to be disabled
just plugin-packages-rebuild
emo plugin install ./target/plugin-packages/<id>
emo plugin enable <id>
```

`just plugin-packages-rebuild` regenerates `target/plugin-packages`. The
packaging script refuses to overwrite an existing output directory, so it must
not replace a package that was already reviewed and installed; `--rebuild` is
the explicit regeneration intent, and it replaces the directory only when it
holds nothing but the packages the script produces. A directory an earlier
release of the script created has exactly that layout, so the rebuild works on
a machine whose packages were built before this script grew an ownership
marker. A directory holding anything else is refused and left untouched. The
recipe builds the `feishu`, `wecom`, and `codex` packages, so `<id>` is one of
those three; the Harness adapter descriptors under
`packaging/harness-adapters/` are planning metadata with no packaging script
and produce no installable package.

`emo plugin remove <id>` fails with `plugin must be disabled before removal`
until the package has been disabled, so the disable step is required. After
reinstalling from a package built for the current core, the range matches and
the plugin is enabled again.

The range is therefore per package, and it states the cores that package build
actually works with:

- The `feishu` and `wecom` channel packages declare `0.1.0..=0.2.0`. They only
  speak the plugin protocol and depend on no core command, so a package built
  from this release loads on a `0.1.0` core as well as on a `0.2.0` core.
- The `codex` Harness package declares `0.2.0..=0.2.0`. It writes a Codex Skill
  that names the `access-guide` CLI command, which only the `0.2.0` core
  provides, so it must not claim support for an older core.
- The Harness adapter descriptors declare `0.1.0..=0.2.0`.

A range must never claim support for a core that cannot run what the package
installs. Widening a lower bound to make an upgrade work is only correct when
the package really does work on that older core.

Two things are easy to confuse, so keep them apart. The protocol and host API
versions did not change between the `0.1.x` and `0.2.0` releases, so the
installed `0.1.0` binaries are wire-compatible with the `0.2.0` host. Wire
compatibility is not what decides loading: the declared range is. A package
built for `0.1.0` still declares `0.1.0..=0.1.0` after the upgrade, because
installing copies the manifest verbatim and an upgrade never rewrites it, so
it is out of range for the `0.2.0` core and its channel stops loading. The
widened `0.1.0..=0.2.0` range describes the packages you build or reinstall
from this release; it does not widen the package already on disk. Reinstalling
is what replaces the stale manifest with one that covers the running core.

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
| Incompatible manifest/API/protocol version | Rejected before install or spawn |
| Core version outside the package's declared range | The package is not loaded and cannot be enabled, but it stays installed and visible: `list` marks it `incompatible-with-this-core`, `info` reports `core_compatible: false`, and the daemon starts without it. Recover with `emo plugin disable <id>` then `emo plugin remove <id>`, then reinstall a package built for the current core |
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

### Plugin-backed adapters

Only Feishu and WeCom are plugin-backed in this slice: their adapter crates are
not linked into `emo-daemon`, and an installed, enabled runtime plugin is their
only load path. If their legacy environment configuration is present while no
enabled plugin provides the channel, `emo-daemon` emits a value-free migration
warning. Install and enable the reviewed plugin wrapper; do not infer runtime
support from the presence of the adapter crate.

The plugin-backed set is one shared table (`PLUGIN_BACKED_CHANNEL_ADAPTERS` in
`emo-plugin-host`), so the diagnostic cannot drift from the plugin-backed
adapters:

| Channel | Configuration variables |
| --- | --- |
| `feishu` | `EMO_FEISHU_APP_ID`, `EMO_FEISHU_APP_SECRET` |
| `wecom` | `EMO_WECOM_BOT_ID`, `EMO_WECOM_BOT_SECRET` |

The warning is emitted once per configured plugin-backed adapter that no enabled
plugin already provides. Every other adapter the base loaded keeps its
host-native environment load path (see
[emo-daemon](../subsystems/emo-daemon.md)), so its configuration is never
silently ignored. That host-native table (`HOST_NATIVE_ADAPTERS` in
`emo-daemon`) is the single source for the host-native set; moving an adapter to
a plugin means moving it from that table to this one.

## Installation rollback

Installation uses a sibling staging directory and never exposes a partially
copied package. Validation after copying must reproduce the source manifest
exactly. On any failure the staging directory is removed and no target package
is published. Because an existing id is rejected rather than replaced,
rollback never needs to overwrite a working installation. Upgrade is future
work and should use a staged generation plus explicit rollback.
