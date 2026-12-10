# Stage 2 Multi-Harness Acceptance E2E Suite

The definitive Stage 2 acceptance test lives in
[`crates/emo/tests/e2e_stage2_multi_harness.rs`](../crates/emo/tests/e2e_stage2_multi_harness.rs)
and exercises real processes against a fresh temporary `$EMO_HOME` with zero
mocked IPC or in-process shortcuts.

## Processes Under Test

- `emo daemon` supervising `emo-plugin-loopback` over private Unix sockets
- `emo ui --port 0` local HTTP server (strictly `127.0.0.1`, per-session token)
- **Harness AI-1 (`claude-code`)** via real `emo mcp --actor claude-code` stdio JSON-RPC
- **Harness AI-2 (`codex`)** via a real `python3` subprocess driving `emo rpc --actor codex` and `emo batch --actor codex`

## End-to-End Acceptance Criteria Verified

1. **Uncurated inbound arrival**: `emo-plugin-loopback` emits an inbound message on `conv_stage2_group`; `/api/roster` remains empty until AI takeover.
2. **AI-1 takeover & automatic roster surfacing**: `claude-code` (`emo mcp`) receives a redacted metadata envelope before takeover, invokes `takeover_conversation`, then reads the exact inbound body. `emo ui` `/api/roster` returns `401` without token and surfaces `conv_stage2_group` with token (`source == "ai_takeover"`, `active_actor_id == "claude-code"`, and source channel badge `Loopback`).
3. **Unauthorized AI-2 redaction & isolation**: `codex` (Python `emo rpc`) reads `conv_stage2_group` and receives `text == None`, and fails closed (`forbidden`) on hijack (`takeover_conversation`), `prepare_send`, and `handoff_session`.
4. **Atomic AI-1 → AI-2 handoff**: `claude-code` hands off the session to `codex` with an in-memory handoff note; `/api/roster` updates `active_actor_id == "codex"` and `claude-code` is immediately demoted (`text == None`, `prepare_send` forbidden).
5. **Single-socket `emo batch` + self-approval guard**: `codex` collapses 3 steps into one reused Unix-socket `emo batch` call (`read_messages`, `invoke_plugin_action` `ping_ext`, and `$steps.0.*`-interpolated `prepare_send`). Self-approval attempts via `emo rpc` (including spoofed `human` actor) and `emo batch` fail closed (`forbidden`), and zero outbound traffic reaches the plugin.
6. **Single-use human approval & replay protection**: Human approves once via `emo ui` (`POST /api/approvals/{id}/approve` with token and `expected_body_sha256`; wrong SHA returns `409 approval_binding_mismatch`), plugin receives the exact outbound message once, and UI + CLI replays fail closed (`approval_replayed`).
7. **Zero-Disk-Body Audit**: Byte-scans every file under `$EMO_HOME` (including `facts.db`, `-wal`, `-shm`) both while the daemon is live and after clean shutdown, proving zero occurrences of the inbound body, handoff note, or outbound reply.

## Running

```sh
CARGO_BUILD_JOBS=2 cargo test --test e2e_stage2_multi_harness
```
