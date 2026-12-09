# emo-plugin-host

`crates/emo-plugin-host` validates and installs local plugin packages and hosts
their bounded subprocess protocol. It does not statically link channel or
Harness adapters.

## Responsibilities

- Parse and validate manifest/API/protocol/core versions.
- Report a package that is out of range for the running core without loading
  it, without enabling it, and without blocking daemon startup.
- Verify a regular, non-symlink entrypoint and its SHA-256 through a fixed-size
  buffer.
- Install from an explicit local directory into a private staging path and leave
  the package disabled.
- Construct enabled channel objects lazily without spawning children.
- Start children with a cleared environment and declared credential names only.
- Bound frames, serialize requests, enforce timeouts, isolate crashes, and
  deduplicate inbound message ids across restarts only after daemon acceptance.
- Keep process existence separate from confirmed platform connectivity, honor
  explicit channel-protocol-v2 idle connectivity, and charge startup/operation
  failures to a bounded backoff budget.
- Treat malformed enabled markers as disabled and preserve them through explicit
  `disable` quarantine rather than deleting operator-controlled content.
- Invoke one-shot Harness planning plugins.

## Public surface

- `PluginManager`: `list`, `info`, `install`, `enable`, `disable`, `remove`,
  `enabled_channels`.
- `PluginChannel`: `emo_core::Channel` implementation backed by a child process.
- `invoke_harness_plugin`: one-shot `harness.plan` invocation.
- `ProtocolRequest`, `ProtocolResponse`, `MAX_FRAME_BYTES`.

The full package and wire rules are in the
[plugin contract](../plugins/contract.md).

## Safety properties

The daemon depends on this crate, not on `emo-channel-*`. Installed executables
are revalidated before spawn. Disabled plugins have no process. Attachment
operations are rejected. The manifest and protocol intentionally grant no
host-mediated filesystem or network capability, but native children inherit
OS-user permissions; declared network domains are metadata, and this slice does
not establish an OS sandbox. See [plugin security](../plugins/security.md).

## Tests

Package tests cover install/enable/disable/remove, duplicate behavior, tampered
executables, shell entrypoints, incompatible versions, symlinked entrypoints,
and bounded-memory executable hashing. Runtime tests cover lazy startup,
truthful connectivity, protocol bounds, timeouts, bounded spawn/validation
failures, credential/connect failures, restarts, deduplication, environment
filtering, and redacted failures.
