# Channel Plugin SDK v1 (Frozen Specification)

This document is the authoritative, concise specification for **Channel Plugin Protocol v1** (`PROTOCOL_VERSION = 1`), frozen in [`crates/emo-proto/src/plugin.rs`](../crates/emo-proto/src/plugin.rs) and [`crates/emo-proto/src/envelope.rs`](../crates/emo-proto/src/envelope.rs).

An `emo` channel plugin is a standalone out-of-process executable managed by the single resident `emo daemon`. Adding a new channel requires **only** implementing this protocol and shipping `<plugin-id>/plugin.json` + `<plugin-id>/bin/<executable>` — zero changes to `emo-core`, `emo-daemon`, `emo`, MCP, or `emo ui`.

---

## 1. Transport, Framing, and Process Lifecycle

- **Wire transport**: UTF-8 newline-delimited JSON (**NDJSON**) over `stdin` (`HostToPlugin`) and `stdout` (`PluginToHost`), tagged with `"type"` in `snake_case`.
- **Max frame size**: `MAX_FRAME_BYTES = 2 * 1024 * 1024` (2 MiB, including trailing `\n`). Oversized frames fail closed.
- **Stream hygiene**:
  - `stdout` is strictly reserved for `PluginToHost` NDJSON frames. Never write logs, banners, or debug output to `stdout`.
  - `stderr` is drained and discarded by the daemon so pipes never block; never write message bodies or secrets to `stderr` or files.
- **Process isolation (`env_clear`)**: The daemon spawns each plugin with a cleared environment, injecting only:
  1. Baseline POSIX vars if present: `PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL`.
  2. Write-only secrets from `$EMO_HOME/secrets/<plugin_id>.json` (`0600`). Plugin A **never** receives Plugin B's secrets.
  3. Declared `required_env` (fail-closed if missing from both isolated secrets and host env) and `optional_env`.

### Lifecycle Sequence

```text
emo-daemon (Host)                         Plugin Process (stdio)
  |-- Hello { protocol_version: 1, host_version } ------------->|  (5s timeout)
  |<-- Hello { protocol_version: 1, plugin_id, channel_id,      |
  |            display_name, capabilities, actions } -----------|
  |-- Connect { channel_id, config: {} } ---------------------->|
  |<-- Status { request_id: null, connected: true, detail } ----|
  |          ... Layer 1 & Layer 2 frames ...                   |
  |-- Shutdown { reason } ------------------------------------->|  (500ms grace
  |<-- Shutdown { ok: true } -----------------------------------|   before kill)
```

1. **Handshake**: `Hello.protocol_version` must equal `1`, and `Hello.plugin_id` / `Hello.channel_id` must match `plugin.json`.
2. **Action merge**: `Hello.actions` and `plugin.json` `actions` are merged; on duplicate `name`, `Hello.actions` takes precedence.
3. **Health checks**: Host may send `Status { request_id }`; plugin replies `Status { request_id: Some(id), connected, detail }`. Plugins may also push unsolicited `Status { request_id: null, ... }` on connect/disconnect.

---

## 2. Two-Layer Capability Model

Channel Plugin Protocol v1 separates **universal messaging parity** (Layer 1) from **platform-unique features** (Layer 2) so the core daemon, CLI, MCP, scripts, and `emo ui` remain 100% channel-agnostic.

### Layer 1: Four Common Messaging Capabilities

| # | Capability | Manifest Flag | Host → Plugin Frame | Plugin → Host Frame | Host Timeout | Notes |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | **Contacts & Groups Directory** | `list_contacts` | `list_contacts` | `contacts` | 5s | Live in-memory friends, groups, and directory entries (`query?`, `limit?`). Never persisted to disk. |
| 2 | **Conversations & History** | `list_conversations`, `fetch_messages` | `list_conversations`, `fetch_messages` | `conversations`, `messages` | 5s / 10s | Live chat list with `unread_count` + on-demand recent `MessageView[]`. Daemon enforces per-actor visibility and falls back to the in-memory ring when `fetch_messages` is undeclared. |
| 3 | **Real-Time Inbound Push** | `receive_text` (**required**) | *(push)* | `inbound` | streaming | Streams `{ envelope, text }` into the daemon's bounded RAM ring buffer. Only metadata & hashes enter `facts.db`. |
| 4 | **Outbound Send (Single / Multi / Group)** | `send_text` | `send` | `send_result` | 15s | Uniformly addresses 1:1 DMs, group chats, and channels via `conversation_id` (+ optional `reply_to`). Multi-target sends stage one approval per target; `send` is dispatched **only** after explicit human single-use approval. |

#### Layer 1 Wire Frames (`HostToPlugin` / `PluginToHost`)

```jsonc
// 1. Contacts & Groups Directory
{"type":"list_contacts","request_id":"ct_1","query":"ops","limit":50}
{"type":"contacts","request_id":"ct_1","contacts":[
  {"contact_id":"user_alice","display_name":"Alice","kind":"friend","handle":"@alice"},
  {"contact_id":"grp_ops","display_name":"Ops Team","kind":"group"}
]}
// PluginContactKind: "friend" | "group" | "other"

// 2a. Conversations List
{"type":"list_conversations","request_id":"conv_1","limit":50}
{"type":"conversations","request_id":"conv_1","conversations":[
  {"conversation_id":"conv_42","title":"Ops Team","kind":"group","unread_count":3,"last_activity_ms":1730000000000}
]}
// PluginConversationKind: "direct" | "group" | "channel"

// 2b. On-Demand Message History
{"type":"fetch_messages","request_id":"hist_1","conversation_id":"conv_42","limit":20}
{"type":"messages","request_id":"hist_1","conversation_id":"conv_42","messages":[
  {
    "seq":1,
    "envelope":{
      "source":"mychannel","conversation_id":"conv_42","message_id":"msg_1",
      "timestamp_ms":1730000000000,"sender_hash":"sha256:abc123","kind":"text","size":5
    },
    "text":"hello"
  }
]}

// 3. Real-Time Inbound Push (Envelope.source must equal channel_id; IDs <= 512 bytes, no control chars)
{"type":"inbound","envelope":{
  "source":"mychannel","conversation_id":"conv_42","message_id":"msg_2",
  "timestamp_ms":1730000001000,"sender_hash":"sha256:abc123","kind":"text","size":12,
  "reply_to":"msg_1","mentions":["bot_1"]
},"text":"status check"}
// MessageKind: "text" | "notice" | "system" | "unknown"

// 4. Outbound Send (single user, group, or channel addressed by conversation_id)
{"type":"send","request_id":"req_1","conversation_id":"conv_42","text":"Approved reply","reply_to":"msg_2"}
{"type":"send_result","request_id":"req_1","ok":true,"message_id":"msg_3","timestamp_ms":1730000002000}
```

> **Multi-target & group semantics**: Plugins route both 1:1 and group destinations through `conversation_id` (using canonical platform IDs, e.g., `chat_id`, `group:<id>`, `user:<id>`). Multi-target delivery is orchestrated above the plugin via `emo batch` / `prepare_send`, which creates one independent, hash-bound single-use approval per recipient/group so the human owner reviews every destination before `HostToPlugin::Send` fires.

---

### Layer 2: Plugin-Declared Unique Extension Actions

Platforms have unique capabilities beyond messaging (e.g., Feishu Docs/Bitable, Slack reactions/pins, Email folders/labels, WeChat Moments). Plugins expose them via **`PluginActionSpec`** without touching `emo` core.

#### Declaration (`PluginActionSpec`)

Declared in `plugin.json` (`"actions"`) and/or `PluginToHost::Hello` (`"actions"`):

```json
{
  "name": "feishu.doc.read",
  "description": "Read metadata of a Feishu cloud document",
  "input_schema": {
    "type": "object",
    "required": ["doc_token"],
    "properties": {
      "doc_token": { "type": "string" }
    }
  },
  "requires_approval": false
}
```

- **`name` validation (`validate_action_name`)**:
  - Length `1..=64` bytes, no ASCII control characters.
  - Must start with `[a-z0-9]`, allowed characters `[a-z0-9._-]`.
  - Dotted namespaces (e.g., `docs.search`, `mail.folder.list`) are supported; trailing `.` and `..` are rejected.
- **`requires_approval` (fail-closed enforcement by daemon)**:
  - `false` — read-only / non-privileged action. Callable by AI actors (`emo rpc`, `emo batch`, MCP `invoke_plugin_action`) and human owner (`emo action invoke`).
  - `true` — privileged / mutating / publishing action. **Unconditionally forbidden** for `ActorKind::Agent` (`error_code: "forbidden"`) and inside `emo batch`. Only `ActorKind::Human` with explicit `approved: true` (`emo action invoke ... --approve` or `emo ui`) can execute it.

#### Layer 2 Wire Frames (15s Host Timeout)

```jsonc
// Host -> Plugin
{"type":"invoke_action","request_id":"act_1","action":"feishu.doc.read","params":{"doc_token":"doxcn123"}}

// Plugin -> Host (success)
{"type":"action_result","request_id":"act_1","ok":true,"data":{"title":"Q4 Plan","revision":7}}

// Plugin -> Host (error)
{"type":"action_result","request_id":"act_1","ok":false,"error":"unknown action `foo`"}
```

---

## 3. Generic Interactive Auth (`AuthStart` / `AuthPoll`)

Plugins that support QR login, auto-discovery, or OAuth declare one or more of `"auth_qr"`, `"auth_discover"`, or `"auth_oauth"` in `capabilities`. `emo connect <plugin-id>` and `emo ui` drive them generically with zero hardcoded channel logic.

- **Session limits**: `emo-daemon` spawns a dedicated short-lived auth process (max `8` concurrent auth sessions, **5 min** TTL, **45s** per-frame timeout).
- **Challenge kinds (`AuthChallengeKind`)**:
  - `"qr"` — plugin returns `qr_url`; host renders terminal/SVG QR automatically (`qrcodegen`) and polls via `auth_poll` until confirmed.
  - `"fields"` — plugin returns `fields: AuthFieldSpec[]` (`key`, `label`, `secret`, `required`, `default_value?`, `placeholder?`); host prompts securely and submits values in `auth_poll.params`.
  - `"oauth_url"` — plugin returns `oauth_url`; host displays/opens the official authorization URL and polls until completion.

```jsonc
// Start auth
{"type":"auth_start","request_id":"auth_1","params":{}}

// Plugin replies with challenge (QR, fields, or OAuth URL)
{"type":"auth_challenge","request_id":"auth_1","session_id":"s_1","kind":"qr",
 "status":"wait","qr_url":"https://official.example/qr/abc","detail":"Scan to link"}

// Host polls until complete
{"type":"auth_poll","request_id":"auth_2","session_id":"s_1","params":{}}

// Plugin completes and hands back write-only secrets
{"type":"auth_complete","request_id":"auth_2",
 "secrets":{"EMO_MYCHANNEL_TOKEN":"..."},"detail":"Authenticated"}

// Or plugin reports an auth error (retryable=false closes the auth session)
{"type":"auth_error","request_id":"auth_2","error":"QR expired","retryable":false}
```

When `AuthComplete` arrives, `emo-daemon` atomically persists `secrets` into `$EMO_HOME/secrets/<plugin_id>.json` (`0600`), **never** echoes secret values in IPC/CLI/UI responses (returning only `configured_keys`), and enables + hot-reloads the plugin.

---

## 4. Zero-Relogin Local-Client-First & Silent Background Launch Guidelines

### Zero-Relogin & Local-Client-First
1. **Authenticate once, persist write-only tokens**: Store official long-lived refresh tokens / bot credentials via `AuthComplete.secrets` into `$EMO_HOME/secrets/<plugin_id>.json` (`0600`). On daemon restart, plugins boot straight into `Connect` using those isolated secrets with zero re-login prompts.
2. **Prefer official auto-discovery over manual forms**: When a platform supports official provider discovery (`auth_discover`, e.g., IMAP/SMTP host/port resolution in `emo-plugin-email`) or official companion QR/OAuth handoff (`auth_qr` / `auth_oauth`), implement `AuthStart`/`AuthPoll` so users connect in one step instead of copying multiple settings manually.
3. **Refresh silently, fail cleanly**: Renew expiring official OAuth tokens in memory and emit `Status { connected: false, detail: "reauth_required" }` only when revocation or expiry genuinely requires user intervention.
4. **Hard security boundary**: Local-client-first means **official APIs, authorized config discovery, and user-consented official login flows only**. Plugins MUST NEVER extract private desktop caches/SQLite DBs, inject into or hook other processes, capture unconsented screenshots/clipboard/AX trees, or bypass OS lock/login screens.

### Silent Background Launch
1. **Strictly headless**: Plugins are spawned by `emo daemon` with piped stdio, no controlling TTY, and detached process group (`emo daemon start` / `emo service install`). Plugins MUST NOT open GUI windows, grab focus, bounce Dock icons, or pop up OS modal dialogs during startup or reconnect.
2. **Outbound-only connections**: Connect outbound to official platform endpoints (WebSocket, long-polling, IMAP/SMTP TLS). Never bind a public TCP listener or introduce a cloud relay. (If a platform requires webhook ingress, forward verified requests through a user-owned gateway to a private `0600` local ingress only.)
3. **Bounded reconnect backoff**: Use exponential backoff with jitter and an optional reconnect attempt budget (`EMO_<ID>_MAX_RECONNECT_ATTEMPTS`). Never spin-loop on network or auth failure.
4. **Fast shutdown**: Respect `HostToPlugin::Shutdown` and exit within **500ms** so `emo daemon stop` and plugin hot-reloads are instantaneous.

---

## 5. `plugin.json` Manifest Schema & Package Layout

Package directory installed via `emo plugin install <dir>` into `$EMO_HOME/plugins/<id>/` (disabled by default until `emo plugin enable <id>` or `emo connect <id>`):

```text
<plugin-id>/
├── plugin.json        # Strict schema (deny_unknown_fields)
└── bin/
    └── emo-plugin-<id>  # Executable (0755)
```

### Schema (`PluginManifest`, `#[serde(deny_unknown_fields)]`)

| Field | Type | Required | Validation Rule |
| --- | --- | --- | --- |
| `manifest_version` | `u32` | Yes | Must be `1`. |
| `id` | `string` | Yes | Slug: `1..=64` bytes, `[a-z0-9][a-z0-9_-]*`. Must match directory name. |
| `channel_id` | `string` | Yes | Slug: `1..=64` bytes, `[a-z0-9][a-z0-9_-]*`. |
| `display_name` | `string` | Yes | Non-empty human-readable label (e.g., `"飞书"`, `"Slack"`). |
| `version` | `string` | Yes | Non-empty semantic version string (e.g., `"0.2.0"`). |
| `protocol_version` | `u32` | Yes | Must be `1`. |
| `entrypoint` | `string` | Yes | Relative POSIX path (e.g., `"bin/emo-plugin-foo"`). No leading `/` or `\`, no `.` / `..`, not `"plugin.json"` or `"enabled"`. |
| `capabilities` | `string[]` | Yes | Must include `"receive_text"`. Optional: `"send_text"`, `"list_conversations"`, `"list_contacts"`, `"fetch_messages"`, `"auth_qr"`, `"auth_discover"`, `"auth_oauth"`. |
| `required_env` | `string[]` | No | Env var **names only** (`[A-Z_][A-Z0-9_]*`, `1..=128`). Never secret values. |
| `optional_env` | `string[]` | No | Env var **names only** (`[A-Z_][A-Z0-9_]*`, `1..=128`). |
| `actions` | `PluginActionSpec[]` | No | Optional Layer-2 extension actions (validated by `validate_action_name`). |

Reference implementation: [`plugins/emo-plugin-loopback`](../plugins/emo-plugin-loopback).

---

## 6. Plugin Conformance Checklist

Before shipping a Channel Plugin Protocol v1 package, verify every item offline (without real credentials or external network):

- [ ] **Manifest**: `plugin.json` passes `PluginManifest::validate()` with zero unknown fields, valid relative `entrypoint`, `manifest_version == 1`, `protocol_version == 1`, `receive_text` declared, and env var **names only**.
- [ ] **Handshake & Shutdown**: Replies to `Hello` within 5s with matching `plugin_id`/`channel_id`; emits `Status` after `Connect`; replies to `Shutdown` and exits cleanly within 500ms.
- [ ] **Frame Hygiene**: Every `stdout` line is a valid UTF-8 `PluginToHost` NDJSON frame (`<= 2 MiB`); zero logs or stray prints on `stdout`.
- [ ] **Layer 1 Coverage**:
  - [ ] `Inbound` envelopes validate (`source == channel_id`, all IDs `<= 512` bytes, no control chars, accurate `size`).
  - [ ] `Send` (if `send_text` declared) returns correlated `SendResult` within 15s for 1:1 and group `conversation_id`s.
  - [ ] `ListContacts`, `ListConversations`, and `FetchMessages` (if declared) return correlated frames within 5s / 5s / 10s, strictly in-memory.
- [ ] **Layer 2 Safety**: Every declared `PluginActionSpec` uses a valid `[a-z0-9._-]` name, includes an accurate JSON Schema `input_schema`, marks all mutating/publishing actions `requires_approval: true`, and returns `ActionResult { ok: false, error }` for unknown actions.
- [ ] **Auth & Secret Isolation**: `AuthStart`/`AuthPoll` emits only `AuthChallenge`/`AuthComplete`/`AuthError`; never writes secrets to temp files or logs; relies solely on daemon-injected env vars from `$EMO_HOME/secrets/<id>.json`.
- [ ] **Zero Disk Body Persistence**: Scanning `$EMO_HOME` (including `facts.db` and logs) after inbound, history fetch, and approved send finds **zero** occurrences of message body canary strings.
- [ ] **Silent Background Operation**: Runs headless with `env_clear()`, zero GUI/focus grabs, bounded reconnect backoff, and official APIs only.

See also: [60-Second Quickstart](quickstart.md).
