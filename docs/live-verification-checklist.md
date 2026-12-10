# emo v2 Live Verification Checklist (Stage 1 Final Integration)

> **Privacy & Honesty Policy**: All live checks below were executed read-only against owner-authorized local desktop clients inside an isolated temporary `$EMO_HOME` (`0700`) with zero foreground-window disturbance. **No contact names, conversation titles, email addresses, usernames, or message bodies were printed, logged, or saved.** Only version strings, backend modes, numeric counts, latencies, and zero-disk-body audit metrics are recorded.

- **Platform**: macOS ARM64 (`aarch64-apple-darwin`)
- **Version**: `emo 0.2.0` (single binary + 7 standalone personal-account plugins)
- **Verification Mode**: Read-only live probe in isolated temp `$EMO_HOME`, followed by clean daemon shutdown and byte-level disk audit

---

## 1. Automated Gate & Release Packaging Summary

| Gate / Artifact | Result | Details |
| :--- | :--- | :--- |
| Workspace gate (`CARGO_BUILD_JOBS=2 just check`) | **PASS** | `fmt`, `clippy -D warnings`, **37/37** workspace tests (core, Stage 2 roster/UI, Stage 3 dispatch, scripting, `emo-store` zero-disk-body architecture) |
| 7 Standalone plugins (`fmt` + `clippy -D warnings` + `cargo test`) | **PASS** | **109 passed, 0 failed, 1 ignored** (`wechat`: 32+1ign, `whatsapp`: 20, `email`: 13, `telegram`: 12, `slack`: 12, `feishu`: 10, `dingtalk`: 10) |
| Combined automated test count | **PASS** | **146 passed, 0 failed, 1 ignored** (all `Cargo.lock` files verified with `--locked`) |
| `emo-0.2.0-aarch64-apple-darwin.tar.gz` | **PASS** | `2,094,520` bytes (`2.00 MiB`), `SHA256SUMS` verified, `emo --version` / `emo skill` (6,105 B) / `emo schema` (27,080 B valid JSON) smoke-tested |
| `emo-plugins-0.2.0-aarch64-apple-darwin.tar.gz` | **PASS** | `10,904,550` bytes (`10.40 MiB`), `SHA256SUMS` verified, `7/7` extracted plugin manifests and binaries verified |

---

## 2. Live Per-Channel Read-Only Verification Matrix

| Channel | Local Client Observed | Backend Selected | Connect | Conversations | Contacts | In-Memory History | Extension Actions Registered | Status |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`wechat` (微信)** | `WeChat.app` v4.2.1 (running, signed in) | macOS native zero-focus desktop bridge (AX + CGWindowList + Vision OCR) | **Connected** (`3.7–4.2 s`) | **10** (`6` direct, `4` group) in `906–1,333 ms` | **10** in `1,796–2,111 ms` | **1** msg (`1` non-empty in-memory body) in `1,225–1,486 ms` | `3` (`moments_browse`, `moments_like`*, `miniprogram_open`*) | **Verified Live (Read-Only)** |
| **`feishu` (飞书)** | `Lark.app` v147.0.7727.149 (`Feishu` running) + `lark-cli` | Local desktop / `lark-cli` zero-relogin adapter | **Connected** (`532–1,094 ms`) | `0` in `206–545 ms` *(IM scope not granted)* | `0` in `8–11 ms` | `n/a` (`calendar_list` action succeeded `rc=0`) | `3` (`doc_read`, `doc_create`*, `calendar_list`) | **Verified Live (Connected + Read Action)** |
| **`dingtalk` (钉钉)** | `DingTalk.app` v9.0.15 (running, signed in) | Local `DingTalk.app` desktop adapter | **Connected** (`23–692 ms`) | **1** (`group`) in `45–65 ms` | `0` in `11–46 ms` | `0` in `15–26 ms` | `2` (`todo_create`*, `approval_list`) | **Verified Live (Read-Only)** |
| **`slack` (Slack)** | `Slack.app` v4.53.292 (installed; silent background `open -g -a`) | Local `Slack.app` desktop adapter (silent background launch, zero focus grab) | **Connected** (`575–1,968 ms`) | **1** (`channel`) in `27–46 ms` | `0` in `87–93 ms` | `0` in `19–23 ms` | `3` (`reaction_add`*, `thread_reply`*, `channel_members`) | **Verified Live (Read-Only)** |
| **`email` (邮件)** | `Mail.app` v16.0 (installed) + `lark-cli mail` | Local mail auto-detect + IMAP/SMTP auto-discovery fallback | **Connected** (`1,236 ms` when local mail probe completes; clean fallback otherwise) | **1** (`direct`) in `91 ms` | `0` in `35 ms` | `0` in `48 ms` | `3` (`folder_list`, `message_mark_read`*, `message_archive`*) | **Verified Live (Local Detection + Clean Fallback)** |
| **`telegram` (Telegram)** | `Telegram.app` v13.5.0 (running, **not signed in**) | Clean login-screen detection; no MTProto credentials configured | Not connected (fail-closed diagnostic: login screen detected) | `0` in `18–64 ms` | `0` in `31–44 ms` | `n/a` | `3` (`message_react`*, `chat_pin`*, `channel_search`) | **Waiting Owner Login** |
| **`whatsapp` (WhatsApp)** | `WhatsApp.app` v26.49.20 (running, **not signed in**) | Clean onboarding-screen detection; zero focus grab / zero crash | Not connected (clean unauthenticated state) | `0` in `5.0 s` | `0` in `2.5–5.0 s` | `n/a` | `3` (`chat.mark_read`, `message.react`*, `status.list`) | **Waiting Owner Login** |

*\* Actions marked with an asterisk declare `requires_approval: true` and are strictly gated behind explicit single-use human approval.*

---

## 3. 4-Pillar AI Access & Daemon Health (Live Run)

| Surface / Check | Result | Measured Metrics |
| :--- | :--- | :--- |
| Resident daemon (`emo daemon start` / `status`) | **PASS** | Start latency `75–305 ms`; resident RSS **`4,608–5,728 KiB` (~4.5–5.6 MiB)** with all 7 plugins installed & enabled |
| CLI (`emo plugin`, `conversations`, `contacts`, `history`, `action list`) | **PASS** | All 7 plugins installed, enabled, and queried cleanly; **20** platform extension actions discovered across 7 channels |
| MCP (`emo mcp --actor live-verify-agent`) | **PASS** | `initialize` + `tools/list` (**17** MCP tools) + `tools/call` (`list_channels`, `list_plugin_actions`) completed in **`18–50 ms`** |
| Batch (`emo batch --actor live-verify-agent`) | **PASS** | 3-step batch (`list_channels`, `list_plugin_actions`, `list_plugin_conversations`) over one persistent Unix-socket connection: **`3/3` steps OK** |
| Doctor (`emo doctor`) | **PASS** | `daemon_running: true`, `facts_db_exists: true`, `facts_db_schema_ok: true`, `installed_plugins: 7` in **`16–30 ms`** |

---

## 4. Zero-Disk-Body Persistence Audit (Post-Live-Read)

After executing live read-only `emo history` (which retrieved a real non-empty WeChat message body strictly in daemon/plugin memory) and cleanly stopping the isolated daemon:

| Audit Check | Observed Value | Verdict |
| :--- | :--- | :--- |
| `facts.db` schema tables | `9` metadata-only tables (`task_facts`, `approval_facts`, `session_facts`, `handoff_facts`, `goal_facts`, `goal_step_facts`, `step_receipt_facts`, `roster_facts`, `sqlite_sequence`) | **PASS** |
| Forbidden body/text/content/payload columns | **`0`** | **PASS** |
| Total files byte-scanned under isolated `$EMO_HOME` | **`199`** | **PASS** |
| In-memory message bodies matched anywhere on disk | **`0` hits** | **PASS** |

---

## 5. Parked Items (Waiting External Login / Human Outbound Approval)

The following items are intentionally parked — **not failed and not faked** — pending owner action:

1. **Waiting Owner Login — `telegram`**: Owner has not signed into local `Telegram.app` (or configured MTProto `EMO_TELEGRAM_API_ID` / `EMO_TELEGRAM_API_HASH`). Plugin cleanly reports login-screen state and guides `emo connect telegram`.
2. **Waiting Owner Login — `whatsapp`**: Owner has not signed into local `WhatsApp.app` (or paired WhatsApp Web QR via `emo connect whatsapp`). Plugin cleanly detects onboarding state without stealing focus or crashing.
3. **Waiting Human Outbound Approval — Live Writes & Sends**: Live outbound message delivery (`emo send` -> `emo approve`) and approval-gated extension actions across all 7 personal channels were intentionally not executed during autonomous read-only verification and await explicit per-action owner approval.
4. **Optional Scope / Fallback Notes**:
   - `feishu`: Live `calendar_list` works immediately via local integration; full Feishu IM conversation/contact reads require IM user-scope authorization on `lark-cli` or OAuth via `emo connect feishu`.
   - `email`: Local `Mail.app` / `lark-cli mail` detection connects automatically when active; standalone IMAP/SMTP fallback requires optional `EMO_EMAIL_ADDRESS` + app-password configuration via `emo connect email`.
