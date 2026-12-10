# emo v2 — 60-Second Quickstart

**emo** is a local-first, zero-message-storage AI messaging plane: one `emo` binary, one resident `emo daemon`, and out-of-process official channel plugins behind a private `0600` Unix socket (`$EMO_HOME/run/emo.sock`).

---

## 1. Build & One-Command Setup (`emo setup`)

Requires Rust `1.89+` and `just` (or a prebuilt `emo` binary).

```sh
# Build the single emo binary (and optionally all 7 official channel plugins)
CARGO_BUILD_JOBS=2 cargo build --release
just build-plugins   # stages plugins under target/dist/plugins/<id>/

# Preview, then run atomic Harness onboarding
./target/release/emo setup --dry-run
./target/release/emo setup
```

`emo setup` atomically:
- Installs a stable copy of `emo` to `$EMO_HOME/bin/emo` (never `/tmp`).
- Registers `emo mcp --actor <harness>` in **Claude Code**, **Codex**, and **Antigravity**.
- Installs the embedded portable `SKILL.md` into each Harness skill directory.

Add `$EMO_HOME/bin` (default `~/.emo/bin`) to your `PATH`:

```sh
export PATH="$HOME/.emo/bin:$PATH"
```

---

## 2. Start the Resident Daemon (`emo daemon start`)

Start `emo daemon` detached in the background and wait until the `0600` Unix socket is ready:

```sh
emo daemon start
emo daemon status
emo doctor
```

Optional: auto-start the daemon silently at macOS login via a user-scoped LaunchAgent (`~/Library/LaunchAgents/io.emo.daemon.plist`):

```sh
emo service install --dry-run
emo service install
```

Stop cleanly at any time with `emo daemon stop`.

---

## 3. Connect Channels with Zero Friction (`emo connect`)

Install any plugin package (disabled by default) and run the single channel-agnostic `emo connect` command:

```sh
# Install a plugin package (e.g. wechat, feishu, dingtalk, telegram, slack, whatsapp, email)
emo plugin install ./target/dist/plugins/<id>

# Zero-perception interactive connect:
# - QR plugins (e.g. wechat): renders a terminal QR automatically, saves tokens write-only, hot-reloads
emo connect wechat

# - Auto-discovery plugins (e.g. email): prompts once and discovers IMAP/SMTP TLS settings
emo connect email

# - Token/API plugins (e.g. feishu, dingtalk, telegram, slack, whatsapp):
#   pass secrets via stdin so they never touch argv or shell history
printf 'EMO_TELEGRAM_BOT_TOKEN=%s\n' "$YOUR_TOKEN" | emo connect telegram --env-stdin
```

Credentials are stored write-only in `$EMO_HOME/secrets/<plugin-id>.json` (`0600`), isolated per plugin, and persisted across daemon restarts so you authenticate once.

---

## 4. Open the Native-Feel Local Web UI (`emo ui`)

```sh
emo ui --port 0
# Prints: http://127.0.0.1:<port>/?token=<32-byte-hex-token>
```

`emo ui` binds strictly to `127.0.0.1` (never `0.0.0.0` or `::`) and gates every route with a per-start 32-byte random token. It provides an adaptive **WhatsApp macOS / Telegram Desktop light-native UI** (with automatic dark mode) where you can:

- Curate your multi-channel roster and see every conversation under active AI control (auto-surfaced with `ai_takeover` + source-channel badges — **zero shadow AI takeovers**).
- Browse live conversations, contacts, and on-demand history (strictly in memory).
- Review and approve or reject AI-staged outbound drafts and privileged extension actions with one click.
- Connect new channels directly via in-UI QR / field / OAuth onboarding.

---

## 5. Use All 4 Harness Access Pillars

Every Harness, script, and human shares the same local Unix-socket IPC and daemon-enforced security boundaries:

### Pillar 1 — CLI (`emo <subcommand>`)
Best for humans, shell checks, and single-use approvals. Outputs JSON to `stdout`, structured error JSON to `stderr`, and fixed exit codes `0`–`5`.

```sh
emo doctor
emo conversations
emo contacts --query ops
emo history --channel feishu --conversation '<chat_id>' --limit 20
emo roster list --ai-only

# Safe send (body via stdin — never enters argv or shell history), then approve once
printf '%s' 'Draft reply text' | emo send --channel feishu --to '<chat_id>' --text-stdin
emo approve <approval_id>
```

### Pillar 2 — MCP (`emo mcp --actor <id>`)
Auto-registered by `emo setup` for Claude Code, Codex, and Antigravity. Stateless stdio JSON-RPC server exposing `list_channels`, `list_conversations`, `list_contacts`, `fetch_messages`, `read_messages`, `wait_messages`, `prepare_send`, `list_sessions`, `list_roster`, `takeover_conversation`, `handoff_session`, `register_actor`, `claim_goal_step`, `report_step_receipt`, `list_goals`, `list_plugin_actions`, and `invoke_plugin_action`.

### Pillar 3 — Portable Skill (`emo skill`)
`emo setup` installs the embedded `SKILL.md` into your Harnesses automatically; print it anytime with `emo skill` to load into any other AI Harness.

### Pillar 4 — AI Custom Scripts (`emo batch` / `emo rpc` / `emo schema`)
Collapse multi-step agent loops into **one** process and **one** persistent Unix-socket connection (saving tokens and round-trip latency):

- **`emo batch --actor <id>`**: Execute a JSON array or NDJSON pipeline with `$steps.<idx>.<path>` and `$prev.<path>` interpolation.
- **`emo rpc --actor <id>`**: Persistent NDJSON stdio bridge for Python/Node/Bash with automatic capability auth and server-side `--actor` enforcement.
- **`emo schema`**: Dump the full machine-readable JSON contract for every `IpcCommand`.

#### Runnable Cookbook Scripts (`examples/scripts/`)

| Script | Pattern | What It Does |
| --- | --- | --- |
| [`examples/scripts/triage_unread.py`](../examples/scripts/triage_unread.py) | `emo rpc` (Python 3, zero deps) | Lists channels, pulls live conversations & contacts, detects unread chats, auto-takes over & surfaces them into the emo roster, and stages draft replies for human approval in one invocation. |
| [`examples/scripts/batch_multi_target.sh`](../examples/scripts/batch_multi_target.sh) | `emo batch` (POSIX / bash 3.2) | Stages targeted outbound drafts to multiple recipients/groups in one single socket call using `$steps.*` / `$prev.*` interpolation and prints a metadata-only human approval summary. |
| [`examples/scripts/invoke_extension_action.py`](../examples/scripts/invoke_extension_action.py) | `emo rpc` (Python 3, zero deps) | Dynamically discovers all plugin-declared Layer-2 extension actions (`list_plugin_actions`), skips `requires_approval: true` actions, and invokes a safe read-only action. |

---

## Hard Security Boundaries (Always Enforced)

1. **Zero disk body persistence**: `facts.db` stores metadata and SHA-256 hashes only; message bodies live strictly in daemon RAM.
2. **Explicit human approval**: AI actors can only stage sends (`prepare_send`); only the human owner (`emo approve <id>` or `emo ui`) may transmit outbound messages.
3. **Server-side `--actor` isolation**: AI callers run as `ActorKind::Agent`, cannot impersonate `human`, and only see message text on conversations assigned with `source_body` visibility.
4. **Private local IPC only**: `0700` run dir + `0600` Unix socket + per-start rotated capability token; no public listeners, no cloud relay, no telemetry.
5. **Official APIs only**: Every channel plugin speaks official platform APIs; see [Channel Plugin SDK v1](plugin-sdk-v1.md) and [Security](security.md).
