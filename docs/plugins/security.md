# Plugin security and privacy

## Trust model

Installing a plugin is an explicit trust decision by the local operating-system
user. A plugin is native executable code. Process separation provides crash
isolation and a narrow data channel; it is not a sandbox against malicious code,
root, or a compromised account.

The host reduces accidental privilege and data exposure:

- only explicit local package directories are accepted;
- manifests cannot execute commands or download code;
- the entrypoint must be one regular file with no symlink in its parent path,
  cannot occupy the reserved package root, and must have a matching SHA-256
  computed through a fixed-size buffer;
- the child environment is cleared and rebuilt from a small base allowlist plus
  declared credential and non-secret configuration names;
- stderr is discarded, stdout is parsed as bounded protocol data, and plugin
  diagnostics are not forwarded;
- the host revalidates the installed package immediately before every spawn.

`network_domains` is declarative review metadata. The portable v1 host does not
install firewall rules or provide an OS network sandbox. Operators must treat
the declared domains as the plugin's expected behavior, not as enforcement.

## No message persistence

The promise remains **emo 客户端不持久化消息** across the plugin boundary.

Allowed in envelopes, logs, task facts, and diagnostics:

- channel, conversation, message, sender-hash, and send references;
- message kind, byte size, status, timestamps, retention counts;
- stable error categories.

Forbidden:

- body/text/content/payload fields in metadata or storage;
- raw platform event JSON;
- filenames, mention text, attachment keys or bytes in logs;
- app secrets, tenant tokens, capability tokens, or credential values.

The v1 wire protocol carries a body only as `body_base64` in the immediate
`channel.next_event` or `channel.send_text` exchange. It is never written to a
plugin package, manifest, SQLite database, log, trace, fixture, snapshot, or
error. Host and reference plugins zeroize encoded frame buffers where
practical. Decoded Harness write buffers and rollback backups use zeroizing
storage, and the parsed Harness plan is cleared on drop. `SecretBytes` and
`MessageView` continue to zeroize plaintext on drop. OS crash dumps and swap
remain outside emo's control.

Fixtures and tests use synthetic values and scan temporary homes/logs for
canaries. Tests never require real credentials or network access.

## Sending is default-off

Two independent controls apply:

1. A plugin must declare `channel.send_text` and `send_scope: "conversation"`.
2. The daemon must explicitly allow sending.

`Policy::default()` and `EMO_ALLOW_SEND` now default to denied. Operators enable
sending with `EMO_ALLOW_SEND=1` and should narrow it with
`EMO_ALLOWED_CHANNELS` and `EMO_ALLOWED_CONVERSATIONS`. Empty allowlists narrow
an already-enabled policy; they never enable sending by themselves.

The host rejects all plugin attachment send/download operations in v1. Parsing
`emo send --file` or setting `EMO_SEND_ROOT` does not grant a plugin attachment
capability; the plugin protocol remains text-only unless a future contract
version adds a separately authorized attachment surface.

## Harness plans are not filesystem authority

Harness plugins return data. They do not receive a writable filesystem handle
and cannot execute a plan. `emo-cli` checks the plugin id and method result,
accepts only exact authorized paths, validates base64, requires exactly `0600`
for the Codex config and `0644` for the emo skill, and uses the existing locked
transactional writer with rollback. Plugin-controlled writes
also reject a symlinked authorized Codex home and symlinks at or below it while
the setup lock is held, so a lexical path check cannot be turned into a write to
a symlink target. Built-in setup retains its established dotfile-symlink behavior. Any
unexpected path, plugin id, content type, mode, or symlink traversal fails closed
before a write is applied.

## Failure and diagnostic rules

Plugins must return stable error categories such as `bad_request`,
`invalid_credential`, `invalid_config`, `missing_config`, `connect_failed`,
`not_permitted`, or `send_failed`. They must not put credentials, message
bodies, platform payloads, local paths containing personal data, or hostnames
in errors. The host deliberately collapses child failures to generic categories
before they reach IPC callers or logs.

Invalid credential/config categories are terminal for a channel runtime.
`connect_failed` and other channel-operation failures use a bounded retry budget
and exponential backoff; they never turn process existence into a connected
status. Startup validation and spawn failures are charged before expensive work,
and permanent package failures are terminal so a damaged entrypoint cannot
trigger repeated whole-file hashing.

A corrupt, incompatible, or tampered package is an availability event, not a
reason to fall back to static linking or execute an unverified entrypoint.
