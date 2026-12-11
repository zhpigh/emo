# emo v2 Live Verification Checklist (Finder Environment & Live 6-Channel E2E)

> **Privacy & Honesty Policy**: All live checks below were executed inside an isolated temporary `$EMO_HOME` (`0700`) under a simulated Finder minimal `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`). Outbound self-send verification was explicitly authorized by the owner and programmatically restricted strictly to the owner's own self-chat (`詹平` / `文件传输助手` / owner's single configured `Mail.app` account / local harness bridge). **No other people's names, conversation titles, email addresses, or private message bodies are printed, logged, or committed.** Only anonymized pass/fail status, counts, latencies, and `disk_bodies=0` audit metrics are recorded.

- **Platform**: macOS ARM64 (`aarch64-apple-darwin`)
- **Version**: `emo 0.2.0` (`emo` CLI/daemon + `emo.app` desktop shell + standalone channel plugins)
- **Verification Environment**: Simulated Finder launch (`PATH=/usr/bin:/bin:/usr/sbin:/sbin`), isolated temporary `$EMO_HOME` (`0700`), fresh build, clean daemon shutdown, and byte-level disk audit

---

## 1. Automated Gate & Desktop Bundle Verification

| Gate / Artifact | Result | Details |
| :--- | :--- | :--- |
| Workspace gate (`CARGO_BUILD_JOBS=2 just check`) | **PASS** | `fmt`, `clippy --workspace --all-targets -D warnings`, **60/60** workspace tests (`emo`: 28, `emo-core`: 16, `emo-daemon`: 9 incl. `augmented_path`, `emo-proto`: 3, `emo-store` architecture: 4) |
| Desktop shell (`apps/emo-desktop` `fmt` + `clippy -D warnings` + `cargo test`) | **PASS** | **28/28** passed (incl. `augmented_path_preserves_existing_and_includes_standard_dirs`) |
| Modified standalone plugins (`fmt` + `clippy -D warnings` + `cargo test`) | **PASS** | **66/66** passed (`feishu`: 15, `email`: 21, `dingtalk`: 14, `slack`: 16) |
| Combined automated test count (this change) | **PASS** | **154 passed, 0 failed** |
| Finder minimal `PATH` resolution (`/usr/bin:/bin:/usr/sbin:/sbin`) | **PASS** | `emo-desktop`, `emo-daemon`, `emo-plugin-feishu`, and `emo-plugin-email` augment `PATH` with `/opt/homebrew/bin`, `/usr/local/bin`, `$HOME/.local/bin`, `$HOME/.emo/bin`; `feishu` resolves `/opt/homebrew/bin/lark-cli` and returns **50** live conversations |
| Stable macOS bundle codesign (`scripts/package-desktop-app.sh --install`) | **PASS** | Signed inner `emo` & `emo-desktop` + `--deep` `.app` bundle with `--identifier io.emo.desktop`; `codesign -dv ~/Applications/emo.app` reports `Identifier=io.emo.desktop` and `codesign --verify --deep --strict` passes |

---

## 2. Live 6-Channel End-to-End Verification Matrix (Finder Minimal `PATH`)

| Channel | Backend Selected | Connect | Read (`ListConversations` / `ListContacts`) | Fetch (`FetchMessages`) | Owner Self-Send (`emo send` -> `emo approve`) | Readback | `disk_bodies` | Status |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`feishu` (飞书)** | Official `lark-cli` (auto-resolved via augmented `PATH`) | **Connected** | **50** convs (`892–936 ms`) / **30** contacts (`1,329 ms`); owner self-match found (`1` exact) | **10** non-empty msgs (`1,104 ms`) | **PASS** (`2,495 ms`, strictly to owner `open_id`) | **PASS** (`2,652 ms`, marker verified in 5 msgs) | **`0`** | **Verified Bidirectional Live** |
| **`wechat` (微信)** | Native zero-focus macOS desktop bridge (SCK/CG + Vision OCR) | **Connected** | **10** convs (`365–626 ms`) / **10** contacts (`459 ms`) | **1** non-empty msg (`511–552 ms`) | **PASS** (`3,158 ms`, strictly to `文件传输助手` with `EMO_WECHAT_ALLOWED_TARGETS` + double header check) | **PASS** (`3,597 ms`, marker verified in 4 msgs) | **`0`** | **Verified Bidirectional Live** |
| **`slack` (Slack)** | Native macOS desktop bridge (zero-focus reads + fail-closed verified send) | **Connected** | **15–16** convs (`792–1,013 ms`) / owner self-DM found (`sl_conv_*`) | **7** live msgs (`611 ms`) | **PASS** (`4,777 ms`, strictly to owner self-DM with `EMO_SLACK_ALLOWED_TARGETS` + double header check + RAII focus restore) | **PASS** (`611 ms`, marker verified in 7 msgs) | **`0`** | **Verified Bidirectional Live** |
| **`email` (邮件)** | Local `Mail.app` (background pre-warmed) + `lark-cli mail` fallback fixed | **Connected** | **14** convs (`9–10 ms` cached) / **11** contacts (`7 ms` cached) | **1–2** non-empty msgs (`329–663 ms`) | **PASS** (`8,298 ms`, strictly to unambiguous single `Mail.app` owner account) | **PASS** (`329 ms`, full SMTP -> IMAP -> `Mail.app` INBOX round-trip verified) | **`0`** | **Verified Bidirectional Live** |
| **`harness` (AI Harness)** | Local AI session auto-discovery + Unix-socket bridge | **Connected** | **13–15** live local sessions (`21–249 ms`) / **15** contacts (`13 ms`) | **2** round-trip msgs (`20 ms`) | **PASS** (local `25 ms`; Unix-socket bridge `13 ms`, `bridge_rx=1`) | **PASS** (outbound + inbound bridge reply verified in RAM) | **`0`** | **Verified Bidirectional Live** |
| **`dingtalk` (钉钉)** | Native macOS desktop bridge (zero-focus reads + fail-closed verified send + portrait QR login detection) | **Connected** (while signed in) -> **Honest Login Screen** | **13** convs (`1,290 ms`) / **9** contacts (`884 ms`); owner self-DM found (`dt_conv_*`) | **1** non-empty msg (`910 ms`) | **Fail-Closed Verified / Waiting Owner Re-Login** (`DingTalk.app` transitioned to `480×638` QR login prompt; zero unintended sends; honest `connected=false` reported) | `n/a` (awaiting owner re-login) | **`0`** | **Read/Fetch Verified Live; Send Blocked on Local Client Re-Login** |

---

## 3. Root-Cause Fixes Verified During Live Testing

1. **Finder minimal `PATH` fix**: Added deduplicated `augmented_path()` across `apps/emo-desktop/src/lifecycle.rs`, `crates/emo-daemon/src/server.rs` + `plugin_host.rs`, `plugins/emo-plugin-feishu/src/local.rs`, and `plugins/emo-plugin-email/src/local_mail.rs`. Finder-launched `emo.app` now resolves `/opt/homebrew/bin/lark-cli` reliably (Feishu jumped from `0` to `50` live conversations under stripped `PATH=/usr/bin:/bin:/usr/sbin:/sbin`).
2. **Stable macOS TCC bundle identity**: Updated `scripts/package-desktop-app.sh` to sign inner binaries and `--deep` bundle with `--identifier io.emo.desktop`, verify `codesign --verify --deep --strict`, and assert `Identifier=io.emo.desktop` on both staged and installed bundles.
3. **Email cold-timeout & `lark-cli mail` flag fixes**: Raised daemon `list_conversations` / `list_contacts` RPC timeout from `5 s` to `12 s`, pre-warmed `LocalMailAdapter` after `Connect` (cutting live reads from `5,030 ms` timeout/`0` convs to `9–10 ms`/`14` convs), raised `CMD_TIMEOUT` to `8 s`, and fixed `lark-cli mail +triage` flags (`--max` and `--format json`).
4. **DingTalk & Slack desktop target support + fail-closed verified send**: Fixed desktop send routing in `emo-plugin-dingtalk` (`runtime.rs`) and `emo-plugin-slack` (`protocol.rs`) to accept opaque desktop IDs (`dt_conv_*`, `dt_contact_*`, `sl_conv_*`, `sl_contact_*`), implemented fail-closed double-header-verified macOS delivery with `EMO_*_ALLOWED_TARGETS` allowlists and RAII clipboard/focus restoration, fixed Slack CJK avatar-prefix / `你` header normalization (`P。詹平 你` <-> `詹平`), and fixed DingTalk portrait `480×638` QR login-screen detection.

---

## 4. Zero-Disk-Body Persistence Audit (Post-Live-Read & Post-Live-Send)

| Audit Check | Observed Value | Verdict |
| :--- | :--- | :--- |
| `facts.db` schema tables | `10` metadata-only tables | **PASS** |
| Forbidden body/text/content/payload columns | **`0`** | **PASS** |
| Isolated `$EMO_HOME` files byte-scanned for live verification markers & canaries | All files scanned (`20` in 6-plugin live run, `5` in bridge audit) | **PASS** |
| Message bodies matched anywhere on disk | **`0` hits (`disk_bodies=0`)** | **PASS** |

---

## 5. Live 6-Channel Precision Locate Verification (Read-Only, Owner-Self Targets Only)

> Executed via live `POST /api/locate` (testing automatic `display_name`/`kind` metadata resolution from `conversation_id` alone) against freshly built `emo` + all 6 plugins inside an isolated temporary `$EMO_HOME` (`0700`). Zero messages sent; strictly restricted to owner-self targets (`詹平` / `文件传输助手` / owner's own `Mail.app` email / owner's local Orca harness session).

| Channel | Anonymized Target | App | `precision` | Bounding `rect` (`x, y, w×h`) | `hint` | Latency | Verdict |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`feishu` (飞书)** | Owner self-DM (`oc_*` / `ou_*` auto-resolved) | `Feishu` | **`deep_link`** | `x=79, y=231, 367×47` | `null` | `4,825 ms` | **PASS** (native deep-link jump + exact row rect) |
| **`email` (邮件)** | Owner self email (`mail:*` auto-resolved) | `Mail` | **`exact_message`** | `x=504, y=0, 936×900` | `null` | `1,183 ms` | **PASS** (selected & opened exact message in `Mail.app`) |
| **`slack` (Slack)** | Owner self-DM (`sl_conv_*` auto-resolved) | `Slack` | **`exact_row`** | `x=69, y=573, 168×37` | `null` | `4,508 ms` | **PASS** (AX/sidebar select + exact row rect) |
| **`wechat` (微信)** | `文件传输助手` (`wx_conv_*` auto-resolved) | `WeChat` | **`exact_row`** | `x=164, y=278, 238×58` | `null` | `3,696 ms` | **PASS** (sidebar row click-select + exact row rect) |
| **`dingtalk` (钉钉)** | QR login screen state (signed-out client) | `DingTalk` | **`window_fallback`** | `x=480, y=131, 480×638` | `钉钉当前处于登录界面，请先扫码登录后再精准定位具体会话` | `1,539 ms` | **PASS** (honest fallback; zero fake `exact_row`) |
| **`harness` (AI Harness)** | Owner local Orca session (`local:*` auto-resolved) | `Orca` | **`exact_window`** | `x=0, y=0, 1440×900` | `null` | `353 ms` | **PASS** (matched & raised exact host window via `AXRaise`) |
