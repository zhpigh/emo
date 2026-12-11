# emo Cross-Platform Client Architecture (7 OSes: 4 Desktop + 3 Mobile)

`apps/emo-mobile/` and `apps/emo-desktop/` establish the Stage 2 seven-platform client
architecture covering **4 desktop OSes** (**macOS**, **Windows**, **Linux**,
**HarmonyOS PC `2in1`**) and **3 mobile OSes** (**iOS**, **Android**,
**HarmonyOS Mobile `phone`/`tablet`**) with **100% shared Rust business/crypto logic**
and **ultra-thin OS WebView shells**.

Because HarmonyOS NEXT natively ships **Phone + Tablet + PC (`2in1`)** in one unified
`.hap` package (`deviceTypes: ["phone", "tablet", "2in1"]`), the HarmonyOS NEXT shell in
`apps/emo-mobile/harmonyos/` serves both **HarmonyOS Mobile** (touch single-column `< 900px`)
and **HarmonyOS PC** (3-column WhatsApp desktop `>= 900px`, free-form resizable window,
immersive titlebar, and keyboard shortcuts).

---

## 1. Seven-Platform Unified Matrix (4 Desktop + 3 Mobile)

```text
                        ┌─────────────────────────────────────────┐
                        │  User's Desktop Host (Local-First Core) │
                        │  emo-daemon (single resident process)   │
                        │  • Official channel plugins (outbound)  │
                        │  • Metadata-only facts.db (0 B bodies)  │
                        │  • Ephemeral `emo pair` (X25519 in RAM) │
                        └───────────────────┬─────────────────────┘
                                            │
                       Local Loopback IPC   │   E2EE Paired Session (X25519 + HKDF-SHA256
                       (macOS/Win/Linux)    │   + ChaCha20-Poly1305, directional keys)
                                            │
         ┌──────────────────────────────────┴──────────────────────────────────┐
         │                                                                     │
┌────────┴──────────────────────────┐           ┌──────────────────────────────┴────────┐
│ Desktop Surfaces (4 OSes)         │           │ Mobile Surfaces (3 OSes)              │
│ • macOS        — tao+wry emo.app  │           │ • iOS (WKWebView)    — Tauri v2       │
│ • Windows      — tao+wry WebView2 │           │ • Android (WebView)  — Tauri v2       │
│ • Linux        — tao+wry WebKitGTK│           │ • HarmonyOS Mobile   — ArkWeb + NAPI  │
│ • HarmonyOS PC — ArkWeb + NAPI    │           │   (phone/tablet, < 900px touch UI)    │
│   (2in1, >= 900px 3-col desktop)  │           │ 100% shared `emo-mobile-core` (Rust)  │
└───────────────────────────────────┘           └───────────────────────────────────────┘
```

| Category | OS / Form Factor | Shell / Runtime | Layout & Ergonomics |
| --- | --- | --- | --- |
| Desktop (1/4) | **macOS** | `apps/emo-desktop` (`tao` + `wry` WKWebView, `emo.app`) | 3-column WhatsApp macOS native light/dark UI, unified titlebar, native Cmd menu |
| Desktop (2/4) | **Windows** | `apps/emo-desktop` (`tao` + `wry` WebView2) | 3-column WhatsApp desktop UI, localhost token-gated loopback |
| Desktop (3/4) | **Linux** | `apps/emo-desktop` (`tao` + `wry` WebKitGTK) | 3-column WhatsApp desktop UI, localhost token-gated loopback |
| Desktop (4/4) | **HarmonyOS PC (`2in1`)** | `apps/emo-mobile/harmonyos` (`ArkWeb` + NAPI -> `libemo_mobile_core.so`) | `>= 900px` 3-column WhatsApp desktop rail + sidebar + chat pane, free-form window resize (`fullscreen`/`split`/`floating`), immersive titlebar, `⌘/Ctrl+K`, `⌘/Ctrl+1..3`, `↑/↓`, `Esc` |
| Mobile (1/3) | **iOS** | `apps/emo-mobile/tauri-mobile` (Tauri v2 + `WKWebView`) | `< 900px` single-column touch UI, safe areas, swipe-back, one-tap approval sheet |
| Mobile (2/3) | **Android** | `apps/emo-mobile/tauri-mobile` (Tauri v2 + `Android WebView`) | `< 900px` single-column touch UI, hardware back button, one-tap approval sheet |
| Mobile (3/3) | **HarmonyOS Mobile (`phone`/`tablet`)** | `apps/emo-mobile/harmonyos` (`ArkWeb` + NAPI -> `libemo_mobile_core.so`) | `< 900px` single-column touch UI (or 3-column on wide tablet landscape) in the exact same `.hap` package |

### Repository Layout (`apps/emo-mobile/` & `apps/emo-desktop/`)

| Path | Role |
| --- | --- |
| [`apps/emo-desktop/`](../apps/emo-desktop/Cargo.toml) | Ultra-lightweight pure-Rust `tao` + `wry` native desktop app for **macOS**, **Windows**, and **Linux** (packaged into macOS `emo.app` via [`scripts/package-desktop-app.sh`](../scripts/package-desktop-app.sh), Linux `.tar.gz` with Freedesktop `.desktop` + Plan-1 icons via [`scripts/package-desktop-linux.sh`](../scripts/package-desktop-linux.sh), and Windows `.zip` with multi-resolution Plan-1 `.ico` via [`scripts/package-desktop-windows.ps1`](../scripts/package-desktop-windows.ps1)). |
| [`apps/emo-mobile/core/`](../apps/emo-mobile/core/Cargo.toml) | Standalone Rust workspace (`emo-mobile-core`, `lib + cdylib + staticlib`) with size-optimized release profile (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`). |
| [`apps/emo-mobile/core/include/emo_mobile_core.h`](../apps/emo-mobile/core/include/emo_mobile_core.h) | Authoritative C-ABI header (`emo_mobile_dispatch_json`, `emo_mobile_free_string`, `emo_mobile_version`). |
| [`apps/emo-mobile/shared-ui/`](../apps/emo-mobile/shared-ui/index.html) | Zero-framework adaptive WhatsApp-native light/dark UI (`index.html` + `mobile-bridge.js`): `< 900px` touch single-column mobile layout (safe areas, bottom tab bar, swipe-back, one-tap approval sheet) seamlessly upgrading to `>= 900px` 3-column desktop layout (56px icon rail, 312px sidebar, warm sand canvas, keyboard shortcuts) for **HarmonyOS PC (`2in1`)** and wide tablets. |
| [`apps/emo-mobile/tauri-mobile/`](../apps/emo-mobile/tauri-mobile/src-tauri/Cargo.toml) | Thin Tauri v2 Mobile shell for **iOS** (`minimumSystemVersion: 15.0`) and **Android** (`minSdkVersion: 26`), with strict CSP and WebView origin allowlisting. |
| [`apps/emo-mobile/harmonyos/`](../apps/emo-mobile/harmonyos/AppScope/app.json5) | Complete DevEco / ArkTS Stage-model shell for **HarmonyOS NEXT** (API 12+, `deviceTypes: ["phone", "tablet", "2in1"]`) wiring `ArkWeb` `javaScriptProxy` -> `libemo_mobile_napi.so` (`napi_bridge.cpp`) -> Rust `libemo_mobile_core.so`, with HarmonyOS PC (`2in1`) free-form window resizing and immersive titlebar support. |

---

## 2. E2EE Pairing & Authenticated Transport

Implemented in [`pairing.rs`](../apps/emo-mobile/core/src/pairing.rs) and
[`crypto.rs`](../apps/emo-mobile/core/src/crypto.rs) using pure-Rust audited crates
(`x25519-dalek`, `hkdf`, `sha2`, `chacha20poly1305`, `subtle`, `zeroize`):

1. **Daemon-Side Ephemeral Pairing (`emo pair` / `pair.create`) & QR URI (`emo-pair://v1?...`)**:
   - The resident `emo-daemon` generates a fresh ephemeral X25519 keypair and 128-bit
     one-time pairing code (5 min default TTL, bounded 30s–15m) strictly in RAM
     (`StaticSecret` + `Zeroizing<String>`, zero bytes written to `facts.db` or logs).
   - `emo pair` prints the scannable terminal QR code (`qrcodegen`) and `emo-pair://v1?...`
     URI; `emo pair --json` and IPC/RPC `pair.create` emit structured metadata for GUI pairing.
   - Carries `endpoint` (or `host`), optional TLS-only `relay` (`wss://` / `https://`),
     desktop X25519 public key `pk` (32 bytes, all-zero keys rejected), short-lived
     `code` (6–64 ASCII `[A-Za-z0-9_-]`), optional `exp` timestamp, `device_id`,
     `name`, and optional `fp` SHA-256 fingerprint prefix check.
   - Disallows control characters, duplicate query keys, userinfo (`@`), and unsafe schemes.
   - `PairingPayload` implements `ZeroizeOnDrop` so the short-lived `pairing_code` is
     wiped immediately after handshake derivation.
2. **X25519 + HKDF-SHA256 Key Schedule**:
   - Mobile generates a fresh X25519 keypair via OS CSPRNG (`getrandom`).
   - ECDH shared secret rejects non-contributory (weak/all-zero) peer keys.
   - HKDF salt binds both public keys in canonical `(mobile_pub, desktop_pub)` order
     plus the short-lived `pairing_code`:
     `salt = SHA-256("emo-mobile-e2ee-v1" || mobile_pub || desktop_pub || pairing_code)`.
   - Separate directional keys and 4-byte nonce prefixes are expanded for
     `MobileToDesktop` (`m2d`) and `DesktopToMobile` (`d2m`), plus a 16-byte `session_id`.
   - All directional keys and nonce prefixes live in `EncryptedSession` with `ZeroizeOnDrop`.
3. **ChaCha20-Poly1305 Frame Envelope**:
   - Deterministic 96-bit nonce = `[4-byte directional prefix || 8-byte big-endian seq]`.
   - Associated Data (AAD) binds `emo-frame-v1 || session_id || direction || seq || caller_aad`.
   - Decryption enforces constant-time `session_id` and nonce equality, rejects reflected
     directions, authenticates Poly1305 tags **before** updating a 64-slot sliding replay
     window, and returns `Zeroizing<Vec<u8>>`.
4. **Resilient E2EE Auto-Reconnect & Heartbeat State Machine ([`transport.rs`](../apps/emo-mobile/core/src/transport.rs))**:
   - `TransportStateMachine` manages deterministic lifecycle states:
     `Disconnected` -> `Connecting` -> `Connected { session_id, last_heartbeat_ms, reconnect_count }` -> `Reconnecting { attempt, backoff_ms, next_retry_at_ms, last_error }` -> `Disconnected`.
   - Capped exponential backoff (`initial_backoff_ms = 1000`, `max_backoff_ms = 30000`, default `max_attempts = Some(8)`) plus periodic encrypted `status` heartbeat probes (`15s` interval / `45s` timeout).
   - `ResilientMobileTransport` holds strictly in-memory `ZeroizeOnDrop` reconnect credentials (never persisted to disk). On transient socket drop or heartbeat timeout, it drops the dead socket, performs a fresh X25519 + HKDF-SHA256 + ChaCha20-Poly1305 re-handshake with mutual `confirm_frame` verification, and transparently resumes encrypted RPC calls.
   - `apps/emo-mobile/shared-ui/index.html` renders a whisper-quiet E2EE status pill (`端到端加密已连接` / `正在连接…` / `正在重连…` / `未配对`) in both mobile (`< 900px`) and HarmonyOS PC `2in1` (`>= 900px`) layouts.

---

## 3. Zero-Disk-Body & Zero-Disk-Avatar Boundary

emo mobile extends the repository's non-negotiable zero-message-storage invariant
([`ADR 0002`](adr/0002-no-message-storage.md) and [`security.md`](security.md)) to
mobile devices and real-client avatars:

| Data Class | Storage Location | Lifecycle / Guarantee |
| --- | --- | --- |
| Live messages (`LiveMessage.body`) | Bounded RAM ring buffer only (`ClientState`) | Zeroized on ring eviction, `clear_memory`, and `Drop`. `disk_body_bytes == 0`. |
| Roster previews (`RosterEntry.last_preview`) | Bounded RAM only | Zeroized on overwrite, eviction, and `clear_memory`. |
| Real-client avatars & group owners (`MobileConversation` / `MobileContact`: `avatar`, `owner_name`, `owner_avatar`) | Bounded RAM only (`ClientState`) | Strictly validated `data:image/{png,jpeg,webp,svg+xml};base64,...` URIs (`<= 32 KiB`, fail-closed on external URLs, `file://`, and active SVGs via [`avatar.rs`](../apps/emo-mobile/core/src/avatar.rs)). Zeroized on overwrite, eviction, and `clear_memory`. `disk_avatar_bytes == 0`. |
| Pending human approval drafts (`ApprovalRequest.draft_body`) | Bounded RAM only | Zeroized on eviction and `clear_memory`. Single-use approval requires exact `expected_body_sha256` binding. |
| Active E2EE keys, pairing code & reconnect credentials | RAM only | `ZeroizeOnDrop` on `EncryptedSession`, `PairingPayload`, and `ResilientMobileTransport` reconnect state. |
| Non-secret pairing metadata (`PersistedDeviceMetadata`) | Optional keychain/preferences JSON | Type-enforced persistence API (`write_metadata_only_file`) accepts ONLY `device_key_id`, `desktop_endpoint`, `relay_endpoint`, `desktop_public_key_b64`, `desktop_key_fingerprint`, `desktop_device_id`, `paired_at_ms`. |

### WebView Hardening

- **iOS (`WKWebView`) & Android (`Android WebView`)**:
  - Strict CSP in `tauri.conf.json`: `default-src 'self'; ... connect-src 'none'; object-src 'none'; frame-ancestors 'none'`.
  - `on_navigation` allowlists only `tauri://localhost` and `http(s)://tauri.localhost`.
  - Minimal capability manifest (`core:default` only — no filesystem, shell, or HTTP plugin permissions).
- **HarmonyOS NEXT (`ArkWeb`)**:
  - `domStorageAccess(false)`, `databaseAccess(false)`, `fileAccess(false)`, `geolocationAccess(false)`, `cacheMode(CacheMode.None)`, `mixedMode(MixedMode.None)`.
  - `onLoadIntercept` allows only `resource://rawfile/shared-ui/*`.
  - `module.json5` requests `ohos.permission.INTERNET` only (zero storage, contacts, or SMS permissions).
- **Untrusted Content Rendering**:
  - `apps/emo-mobile/shared-ui/index.html` renders all inbound/outbound message bodies
    and approval drafts strictly via `textContent` (never `innerHTML`).

---

## 4. Unified JSON-RPC Bridge & FFI Surface

All three mobile shells invoke the exact same JSON-RPC contract defined in
[`bridge.rs`](../apps/emo-mobile/core/src/bridge.rs):

- **iOS & Android (Tauri v2)**: `invoke("emo_mobile_dispatch", { requestJson })` -> `emo_mobile_core::handle_bridge_request`
- **HarmonyOS NEXT (ArkWeb)**: `window.emoNative.dispatchJson(requestJson)` -> `libemo_mobile_napi.so` (`napi_bridge.cpp`) -> C-ABI `emo_mobile_dispatch_json` + `emo_mobile_free_string`

Supported methods:

- `pair_parse` — validate `emo-pair://v1?...` URI and return non-secret preview + key fingerprint
- `handshake_init` — derive X25519 + HKDF-SHA256 + ChaCha20-Poly1305 session and return mobile public key & session ID
- `encrypt_frame` — encrypt plaintext/JSON payload with monotonic sequence and AAD binding
- `decrypt_frame` — authenticate, replay-check, decrypt, and optionally apply sync batches (`apply_sync: true`)
- `state_snapshot` — return RAM stats (`disk_body_bytes: 0`, `disk_avatar_bytes: 0`), E2EE `connection_state`, surfaced roster (with in-memory `avatar`, `owner_name`, `owner_avatar`), in-memory `contacts`, messages for a conversation, and approvals
- `roster_filter` — filter surfaced conversations by `channel_id`, `ai_only`, `auto_surfaced_only`, `pending_approvals_only`, or `query`
- `approval_decide` — enforce single-use human approval with SHA-256 body binding and optional encrypted decision frame emission
- `clear_memory` — zeroize and wipe all RAM messages, avatars, contacts, previews, approvals, roster entries, and active session/reconnect keys
- `sync_apply` / `export_metadata` — apply decrypted sync batches (`roster`, `contacts`, `messages`, `approvals`) or export strictly non-secret `PersistedDeviceMetadata`
- `transport_connect` / `transport_call` / `transport_status` / `transport_heartbeat` / `transport_reconnect` / `transport_disconnect` — live TCP E2EE session management with heartbeat liveness checks and transparent X25519 re-handshake on transport drop

---

## 5. Cross-Platform Desktop Packaging & Build Commands

### Native Desktop Packaging (`apps/emo-desktop`: macOS, Linux, Windows)

All three desktop OSes share the single pure-Rust `apps/emo-desktop` (`tao` + `wry`) binary
using the official Plan-1 Flat 2D Swiss Interlock icon (adaptive monochrome template in the
macOS menu bar; full-color `#111417` / `#FFFFFF` / `#10B981` squircle for Windows & Linux
window/tray icons and OS bundles):

```sh
# macOS (emo.app bundle -> emo-app-<ver>-macos-arm64.tar.gz via scripts/package-release.sh)
/bin/bash scripts/package-desktop-app.sh --out-dir target/dist

# Linux (emo-app-<ver>-linux-x64.tar.gz with Freedesktop .desktop + Plan-1 PNG/SVG icons)
/bin/bash scripts/package-desktop-linux.sh --out-dir target/dist

# Windows PowerShell (emo-app-<ver>-windows-x64.zip + full Windows 3-package release)
pwsh -File scripts/package-desktop-windows.ps1 -OutDir target\dist
pwsh -File scripts/package-release-windows.ps1 -Build -OutDir target\release-dist
```

GitHub Actions CI ([`.github/workflows/ci.yml`](../.github/workflows/ci.yml)) runs `fmt`,
`clippy --all-targets -- -D warnings`, and `cargo test` across `macos-latest`, `ubuntu-latest`
(with GTK3 + WebKitGTK 4.1 + Ayatana AppIndicator headers), and `windows-latest` (core +
desktop + all 8 standalone plugins + PowerShell script syntax), and
[`.github/workflows/release.yml`](../.github/workflows/release.yml) automatically publishes all
three complete release bundles (`emo`, `emo-app`, `emo-plugins`) for macOS (`macos-arm64`),
Windows (`windows-x64`), and Linux (`linux-x64`) with unified `SHA256SUMS`.

### Shared Rust Mobile Core (macOS / Linux)

```sh
cd apps/emo-mobile/core
CARGO_BUILD_JOBS=2 cargo fmt --check
CARGO_BUILD_JOBS=2 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=2 cargo test
CARGO_BUILD_JOBS=2 cargo build --release
```

### iOS (Tauri v2 Mobile)

- **Prerequisites**: macOS host with full Xcode + iOS SDK (`xcodebuild`), Apple Developer signing profile (for device IPA), `rustup target add aarch64-apple-ios`, `cargo install tauri-cli --version '^2'`.
- **Commands**:
  ```sh
  ./apps/emo-mobile/tauri-mobile/scripts/build-mobile.sh check-env
  ./apps/emo-mobile/tauri-mobile/scripts/build-mobile.sh ios-sim
  ./apps/emo-mobile/tauri-mobile/scripts/build-mobile.sh ios
  ```

### Android (Tauri v2 Mobile)

- **Prerequisites**: Android Studio / SDK (`ANDROID_HOME`), Android NDK (`NDK_HOME`), Java 17+, `rustup target add aarch64-linux-android`, `cargo install tauri-cli --version '^2'`.
- **Commands**:
  ```sh
  ./apps/emo-mobile/tauri-mobile/scripts/build-mobile.sh android-apk
  ./apps/emo-mobile/tauri-mobile/scripts/build-mobile.sh android
  ```

### HarmonyOS NEXT (DevEco Studio + ArkWeb + NAPI)

- **Prerequisites**: DevEco Studio 5.0+ (HarmonyOS NEXT API 12+ SDK), `OHOS_NDK_HOME` pointing to `<sdk>/openharmony/native`, `rustup target add aarch64-unknown-linux-ohos`, HarmonyOS app signing certificate for device install.
- **Commands**:
  ```sh
  OHOS_NDK_HOME=/path/to/openharmony/native ./apps/emo-mobile/harmonyos/build-ohos-rust.sh
  # Then open apps/emo-mobile/harmonyos in DevEco Studio (or run hvigorw assembleHap)
  ```

---

## 6. Honest Build Readiness Status

| Component / Gate | Status | Verified Evidence / Remaining Prerequisite |
| --- | --- | --- |
| `emo-desktop` cross-platform fmt, clippy & tests (macOS + Windows cross-target) | **Verified locally** | `40/40` unit tests passed on macOS (`aarch64-apple-darwin`) and `cargo clippy --target x86_64-pc-windows-msvc --all-targets -- -D warnings` passed with 0 warnings; Linux (`ubuntu-latest`) & Windows (`windows-latest`) native jobs run in CI. |
| `emo-mobile-core` formatting & lint (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`) | **Verified locally** | Passed with 0 warnings on `aarch64-apple-darwin`. |
| `emo-mobile-core` unit & E2E tests (`cargo test`) | **Verified locally** | **20/20 passed** (11 unit + 9 E2E: pairing validation, bidirectional X25519+ChaCha20-Poly1305 session, tamper/wrong-key/AAD/reflection/replay rejection, C-ABI FFI round-trip, roster auto-surface + `wecom`/`wechat` separation + bounded caps, SHA-256 single-use approval, zero-disk-body & zero-disk-avatar audit, real-client avatar & group owner sanitization, deterministic E2EE auto-reconnect exponential backoff + live loopback re-handshake recovery). |
| `emo-mobile-core` release footprint (`cargo build --release`) | **Verified locally** | `libemo_mobile_core.dylib`: **519,696 bytes (~507.5 KiB)**; `libemo_mobile_core.a`: **22,527,016 bytes (~21.48 MiB unlinked archive)**; `libemo_mobile_core.rlib`: **4,073,856 bytes (~3.89 MiB)**. |
| `emo-mobile-core` cross-target type/compile check (`aarch64-apple-ios`, `aarch64-linux-android`) | **Verified locally** | `cargo check --target aarch64-apple-ios` and `cargo check --target aarch64-linux-android` both passed cleanly with 0 warnings. |
| C-ABI header, Shell scripts, JSON/JSON5 manifests, Shared UI JS | **Verified locally** | `clang -fsyntax-only -Wall -Wextra -Werror emo_mobile_core.h`, `/bin/bash -n` on both scripts, `python3 -m json.tool` on all `.json`/`.json5` files, `node --check` on `mobile-bridge.js` and inline `index.html` script, `cargo fmt --check` on `tauri-mobile/src-tauri`. |
| iOS `.ipa` archive & device signing | **Awaiting `cargo-tauri` CLI & Apple signing** | Xcode 26.3 (`17C529`) and `aarch64-apple-ios` target are present, but `cargo-tauri` CLI and Apple Developer provisioning/signing are not configured on this build host. |
| Android `.apk` / `.aab` build & signing | **Awaiting Android SDK / NDK & `cargo-tauri`** | `ANDROID_HOME`, `NDK_HOME`, and `cargo-tauri` are not installed on this build host. |
| HarmonyOS NEXT `.hap` build & `aarch64-unknown-linux-ohos` `.so` linking | **Awaiting DevEco Studio / OHOS NDK & signing** | `aarch64-unknown-linux-ohos` target, `OHOS_NDK_HOME`, `hvigorw`, and HarmonyOS signing certs are not installed on this build host. |
