# Plugin contract

This is the trust and wire boundary between emo and independently built
plugins. It is intentionally small and versioned. The normative manifest types
are in [`emo-plugin-host`](../../crates/emo-plugin-host/src/lib.rs); the process
runtime is in [`runtime.rs`](../../crates/emo-plugin-host/src/runtime.rs).

## Package layout

```text
<plugin-id>/
  plugin.json
  bin/<executable>
```

Installation copies an explicit local directory to
`$EMO_HOME/plugins/<plugin-id>/`. The installed directory name is taken from
(and must equal) the manifest `id`; the source directory may have any name.
Installed packages are disabled until `emo plugin enable <id>` creates the
private `enabled` marker. There is no registry, downloader, installer hook, or
manifest-driven command execution.

## Manifest

```json
{
  "manifest_version": 1,
  "id": "feishu",
  "display_name": "飞书",
  "version": "0.2.0",
  "plugin_type": "channel",
  "api_version": 1,
  "protocol_version": 2,
  "core_compatibility": {
    "min_core_version": "0.1.0",
    "max_core_version": "0.2.0"
  },
  "entrypoint": "bin/emo-plugin-feishu",
  "integrity": { "sha256": "<64 lowercase hex characters>" },
  "permissions": {
    "network_domains": ["open.feishu.cn"],
    "credential_variables": [
      { "name": "EMO_FEISHU_APP_ID", "required": true },
      { "name": "EMO_FEISHU_APP_SECRET", "required": true }
    ],
    "environment_variables": ["EMO_FEISHU_DOMAIN"],
    "capabilities": ["channel.receive_text", "channel.send_text"],
    "send_scope": "conversation",
    "attachments": false
  },
  "config_schema": {
    "type": "object",
    "additionalProperties": false,
    "properties": {}
  },
  "lifecycle": {
    "startup": "on_demand",
    "shutdown": "graceful_then_terminate",
    "request_timeout_ms": 5000,
    "max_in_flight": 1,
    "crash_policy": "bounded_restart"
  }
}
```

Validation is fail-closed:

- `manifest_version` and `api_version` must be `1`.
- Channel `protocol_version` must be `1` or `2`. Harness plugins remain
  protocol v1 only.
- The core version must be within the inclusive semantic-version range.
- `id` is 1–64 lowercase ASCII letters, digits, or hyphens and starts with a
  letter. `display_name` is a non-empty, control-free label of at most 64
  characters and is used for channel identity shown to operators.
- `entrypoint` is a relative path whose `/`-separated components contain only
  ASCII letters, digits, dots, underscores, and hyphens. Empty components, `.`
  and `..`, absolute paths, shell fragments, symlinks in the entrypoint or any parent
  component, and non-regular files are rejected. The reserved root names
  `enabled` and `plugin.json` cannot be entrypoint path components at the root.
- The entrypoint is at most 256 MiB and its SHA-256 must match. Integrity is
  checked at install/list/info and again immediately before spawn. Hashing reads
  through a fixed-size 64 KiB buffer rather than loading the executable into
  memory.
- `startup` must be `on_demand`, `shutdown` must be
  `graceful_then_terminate`, and `crash_policy` must be `bounded_restart`.
- Timeout is 1–60,000 ms. `max_in_flight` is 1–1024; the v1 runtime serializes
  requests, so the effective in-flight count is one.
- `attachments` must be `false` in v1.
- Capabilities must be unique and must not cross plugin types. Channel plugins
  must declare `channel.receive_text`. Declaring `channel.send_text` requires
  `send_scope: "conversation"`.
- Harness plugins must declare only `harness.plan` and must not declare a send
  scope.
- `config_schema` must be an object schema with `additionalProperties: false`.
  The initial profile accepts no configuration properties (`properties` may be
  absent or empty); this prevents unvalidated configuration from crossing the
  boundary before a complete schema evaluator is added.

### Permissions are declarations, not self-authorization

`network_domains` records the expected outbound destinations for review. The
manifest and protocol grant no network capability, and emo does not intentionally
provide network authority through the plugin contract. This is not an enforced
firewall: a plugin remains native executable code running as the local OS user
and inherits that user's OS permissions, including any filesystem and network
access those permissions already allow. Process separation is not an OS sandbox,
so this slice does not establish OS-level confinement.

Likewise, Harness plan output is data evaluated by `emo-cli`; the contract does
not intentionally grant the plugin a host-mediated filesystem capability. That
statement does not mean the native child cannot access files allowed by its
inherited OS permissions.

`credential_variables` contains secret environment-variable **names**, never
values. `environment_variables` declares non-secret configuration such as an
official API domain or WebSocket URL override; it must not be used to smuggle
secrets past credential review. Names must be unique across both lists.
The host starts children with a cleared environment and copies only:

- `PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL`, `SSL_CERT_FILE`, `SSL_CERT_DIR`;
- variables explicitly declared by the manifest.

Required credentials must be present or spawn fails with a redacted diagnostic.
No credential is written to the manifest, package, command line, log, or test
artifact.

`channel.send_text` is capability metadata only. Sending is still denied by the
daemon policy unless the operator sets `EMO_ALLOW_SEND=1` and any desired
channel/conversation allowlists. Attachment send and download are rejected by
the v1 host.

### Host-native email migration exception

Email is an explicit host-native exception while channel adapters move to
plugins. Its unified-email contract includes a two-step, in-memory draft flow:
the first send prepares an opaque `email:draft:` handle, and delivery reuses
that handle with identical content. The draft binds the resolved account and
identity, recipients, subject, thread parent, exact body digest, and attachment
names and hashes. It is a binding/replay-control mechanism, not an approval
capability. Attachment delivery additionally requires owner enablement,
`EMO_SEND_ROOT`, and a daemon-owned, short-lived, single-use approval created
only after interactive `emo email approve --draft <handle>` review and the
exact confirmation phrase. Neither MCP nor a plugin can mint or satisfy that
approval.

Plugin contract v1 cannot represent those semantics: `channel.send_text` is a
single text-only operation, `attachments` must be `false`, and the protocol has
no draft, review, or approval method. Email therefore remains host-native and
must not be registered or advertised as a v1 channel plugin. A v1 plugin must
not claim draft support, attachment send/download, or owner approval, and it
must not treat a draft handle or caller-supplied flag as approval.

Email credentials are also resolved by the host from dynamic
`EMO_EMAIL_ACCOUNT_<PREFIX>_*` names, where `<PREFIX>` is the uppercase account
id with non-alphanumeric characters replaced by underscores; prefix collisions
fail closed. V1 manifests require literal, unique variable names and have no
dynamic-name pattern support. These host account variables must not be copied
into plugin manifests or exposed to plugin children. Migrating email to a
plugin requires a new contract version that preserves equivalent draft binding
and replay denial, recipient allowlists, explicit per-send attachment approval,
and host-owned dynamic credential resolution (or opaque host-mediated
credentials) without weakening the unified-email security boundary. Until that
contract exists, the host-native email path remains authoritative.

## Process protocol

One UTF-8 JSON object per line on stdin/stdout. A frame, including its newline,
must be at most 2 MiB. stderr is discarded by the host. Plugins must not print
logs or diagnostics to stdout.

Request:

```json
{
  "protocol_version": 2,
  "request_id": 1,
  "method": "channel.next_event",
  "params": { "wait_ms": 1000 }
}
```

Response:

```json
{
  "protocol_version": 2,
  "request_id": 1,
  "ok": true,
  "result": { "connected": true, "event": null }
}
```

Failure:

```json
{
  "protocol_version": 2,
  "request_id": 1,
  "ok": false,
  "result": null,
  "error_code": "send_failed"
}
```

The host checks protocol version and matching request id, and the response must
echo the request's protocol version. Channel plugins may accept protocol v1 or
v2; Harness plugins use v1. Plugin error strings are not forwarded to callers or
logs; the host returns a generic category such as `plugin request timed out` or
`plugin process failed`.

Stable `error_code` values have host-side lifecycle semantics:

- `invalid_credential`, `invalid_config`, and `missing_config` are terminal for
  the channel runtime. The child is stopped and the channel remains unavailable
  until the daemon restarts after repair.
- `connect_failed` leaves the channel non-connected and is retried with bounded
  exponential backoff.
- Other `channel.next_event` failures consume the same bounded runtime budget.
  Other send failures are ordinary request rejections.

`ok` and `error_code` are not independent: `error_code` must be `null` exactly
when `ok` is `true`, and a non-null `error_code` must be accompanied by
`ok: false`. The host treats a non-null `error_code` as authoritative
regardless of `ok`, because the plugin reported a failure. The mapping above is
applied before the error code is zeroized, so `{"ok": true, "error_code":
"invalid_credential"}` is terminal: the child is stopped and the runtime does
not loop as if the poll had idled. A plugin that reports a failure with `ok:
true` gets no success semantics; a plugin that reports success must send
`error_code: null`.

### Channel methods

| Method | Params | Result |
| --- | --- | --- |
| `channel.next_event` (v1) | `{ "wait_ms": 1000 }` | `null` for timeout/non-text, or `{ "envelope": {...}, "body_base64": "..." }` |
| `channel.next_event` (v2) | `{ "wait_ms": 1000 }` | `{ "connected": boolean, "event": null }` or `{ "connected": true, "event": { "envelope": {...}, "body_base64": "..." } }` |
| `channel.send_text` | `{ "conversation_id": "...", "text_base64": "...", "reply_to": null }` | serialized `SentRef` |
| `shutdown` | `null` | `null`, then exit |

The envelope contains references and metadata only. It must not contain a body,
text, content, payload, raw platform event, credential, or attachment key. The
base64 field is the only body carrier and exists only for the lifetime of the
request/response exchange. Channel plugins drop non-text events.

### Identifier and reference limits

Every envelope identifier is bounded to 512 UTF-8 bytes
(`MAX_IDENTIFIER_BYTES` in `emo-core`). `source`, `conversation_id`,
`message_id`, `sender_hash`, `reply_to`, and every mention must stay within
that limit. A larger identifier is rejected as an invalid envelope: the host
stops the child and restarts the channel pump instead of retaining the value.
The same bound applies to the conversation id and reply reference the host
sends, to the message id the host validates on a send result, and to the
references the task-fact store writes. The bound limits identifier bytes only;
it never carries, logs, or persists message content.

Host-side deduplication retains a fixed-size SHA-256 digest per accepted
message id instead of the raw identifier, and keeps at most 2048 entries. The
retained key payload is therefore bounded by a documented budget of 131072
bytes (`DEDUPE_BYTE_BUDGET` in `emo-plugin-host`); the remaining container
overhead is bounded by the same fixed entry count. No raw identifier is
retained, so the deduplication memory does not grow with the identifier length
a plugin chooses.

Process existence is not platform connectivity. Protocol v1's bare `null` result
is ambiguous between timeout and disconnect, so the host fails closed and keeps
`connected=false`. Protocol v2 makes idle connectivity explicit: an idle result
reports the adapter's current `connected` value, including `false` after a
disconnect or close; a v2 event must report `connected=true`. A validated inbound
message or successful send reference also confirms connectivity. Errors, child
exit, protocol failure, and shutdown clear the connected state. Spawn, package
validation, and unrelated protocol successes never mark a channel connected.

Host-side deduplication records a message id only after the daemon confirms
acceptance through the host-owned acknowledgement callback. A rejection or
cancelled acceptance therefore leaves the same id retryable if the platform
redelivers it; accepted duplicates remain suppressed by the bounded in-memory
set. Protocol-v2 channel plugins must not suppress a redelivered id before host
acceptance: they return platform retries, and the host is the authoritative
post-acceptance deduplicator. The Feishu and WeCom reference adapters follow this
rule so a rejected delivery cannot be lost inside the plugin.

### Harness methods

| Method | Params | Result |
| --- | --- | --- |
| `harness.plan` | setup context supplied by `emo-cli` | declarative plan |
| `shutdown` | `null` | `null`, then exit |

The Harness protocol does not intentionally grant a plugin host-mediated
filesystem capability: a plan is data, not an executable write instruction. The
native plugin process still inherits its OS user's permissions and is not
sandboxed by this slice. The Codex reference plan returns `plugin_id`, `label`,
`detected`, `evidence`, `writes`, and `restart`. Each write contains an exact
`path`, base64 `bytes_base64`, and integer `mode`. The CLI accepts only the two
exact Codex paths, requires exactly `0600` for the config and `0644` for the
skill, validates base64, rejects symlink traversal at or below the Codex home,
and applies the plan through the existing locked rollback-capable setup writer.

## Versioning and compatibility

- Manifest version changes when the package format changes incompatibly.
- Host API version changes when manifest semantics change incompatibly.
- Protocol version changes when the JSON wire format changes incompatibly.
  Channel protocol v2 deliberately changes `channel.next_event`'s idle result to
  carry explicit connectivity; the host retains v1 support for existing channel
  plugins. Harness protocol remains v1.
- Plugin `version` is independent and uses semantic versioning.
- Core compatibility is an inclusive `min`/`max` range. Unknown or incompatible
  versions are rejected before execution. A package that is out of range for
  the running core is not loaded, cannot be enabled, and does not block daemon
  startup; it stays installed and visible so the owner can recover it. See
  [plugin lifecycle](lifecycle.md#upgrading-the-core-with-packages-already-installed).
- The range states the cores that package build actually works with. Its
  lower bound must never name a core that cannot run what the package
  installs, and its upper bound must be the core release the package ships
  with, so a fresh install of the shipped packages loads them.
- Additive optional fields may be introduced within v1 only if old hosts can
  ignore them safely. The current host rejects unknown manifest fields by
  default through `serde`, so new fields require a deliberate compatibility
  change.

## Privacy requirements

Plugins must not persist or log message bodies, filenames, attachment bytes,
credentials, full platform events, or raw sender identifiers. Diagnostics use
stable categories only. Encoded request/response buffers, decoded Harness write
buffers, and rollback backups are zeroized where practical, and parsed Harness
plan strings are cleared on drop. The daemon's SQLite store remains task facts
only; see [ADR 0002](../adr/0002-no-message-storage.md).
