# emo Mobile Architecture (iOS / Android / HarmonyOS NEXT)

`apps/emo-mobile/` establishes the Stage 2 three-platform mobile foundation for
**iOS**, **Android**, and **HarmonyOS NEXT**, complementing the desktop surfaces
(**macOS**, **Windows**, **Linux**) to form a unified 6-platform client architecture
with **100% shared Rust business/crypto logic** and **ultra-thin OS WebView shells**.

---

## 1. Six-Platform Unified Architecture

```text
                        ┌─────────────────────────────────────────┐
                        │  User's Desktop Host (Local-First Core) │
                        │  emo-daemon (single resident process)   │
                        │  • Official channel plugins (outbound)  │
                        │  • Metadata-only facts.db (0 B bodies)  │
                        └───────────────────┬─────────────────────┘
                                            │
                       E2EE Paired Session (X25519 + HKDF-SHA256
                       + ChaCha20-Poly1305, directional keys)
                                            │
         ┌──────────────────────────────────┴──────────────────────────────────┐
         │                                                                     │
┌────────┴──────────────────────┐               ┌──────────────────────────────┴────────┐
│ Desktop Surfaces (3 platforms)│               │  Mobile Surfaces (3 platforms)        │
│ • macOS / Windows / Linux     │               │  100% shared `emo-mobile-core` (Rust) │
│ • Local `emo ui` / Desktop    │               │  + shared `shared-ui/` (no JS fwks)   │
└───────────────────────────────┘               ├───────────────────────────────────────┤
                                                │ iOS (WKWebView)     — Tauri v2 Mobile │
                                                │ Android (WebView)   — Tauri v2 Mobile │
                                                │ HarmonyOS NEXT      — ArkWeb + NAPI   │
                                                └───────────────────────────────────────┘
```

### Repository Layout (`apps/emo-mobile/`)

| Path | Role |
| --- | --- |
| [`apps/emo-mobile/core/`](../apps/emo-mobile/core/Cargo.toml) | Standalone Rust workspace (`emo-mobile-core`, `lib + cdylib + staticlib`) with size-optimized release profile (`opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`). |
| [`apps/emo-mobile/core/include/emo_mobile_core.h`](../apps/emo-mobile/core/include/emo_mobile_core.h) | Authoritative C-ABI header (`emo_mobile_dispatch_json`, `emo_mobile_free_string`, `emo_mobile_version`). |
| [`apps/emo-mobile/shared-ui/`](../apps/emo-mobile/shared-ui/index.html) | Zero-framework WhatsApp-native light/dark mobile UI (`index.html` + `mobile-bridge.js`): safe-area insets, bottom tab bar, swipe-back chat view, one-tap approval sheet, channel badges (`wechat` / `wecom` strictly separated). |
| [`apps/emo-mobile/tauri-mobile/`](../apps/emo-mobile/tauri-mobile/src-tauri/Cargo.toml) | Thin Tauri v2 Mobile shell for **iOS** (`minimumSystemVersion: 15.0`) and **Android** (`minSdkVersion: 26`), with strict CSP and WebView origin allowlisting. |
| [`apps/emo-mobile/harmonyos/`](../apps/emo-mobile/harmonyos/AppScope/app.json5) | Complete DevEco / ArkTS Stage-model shell for **HarmonyOS NEXT** (API 12+) wiring `ArkWeb` `javaScriptProxy` -> `libemo_mobile_napi.so` (`napi_bridge.cpp`) -> Rust `libemo_mobile_core.so`. |

---

## 2. E2EE Pairing & Authenticated Transport

Implemented in [`pairing.rs`](../apps/emo-mobile/core/src/pairing.rs) and
[`crypto.rs`](../apps/emo-mobile/core/src/crypto.rs) using pure-Rust audited crates
(`x25519-dalek`, `hkdf`, `sha2`, `chacha20poly1305`, `subtle`, `zeroize`):

1. **QR / Pairing URI (`emo-pair://v1?...`)**:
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

---

## 3. Zero-Disk-Body Boundary

emo mobile extends the repository's non-negotiable zero-message-storage invariant
([`ADR 0002`](adr/0002-no-message-storage.md) and [`security.md`](security.md)) to
mobile devices:

| Data Class | Storage Location | Lifecycle / Guarantee |
| --- | --- | --- |
| Live messages (`LiveMessage.body`) | Bounded RAM ring buffer only (`ClientState`) | Zeroized on ring eviction, `clear_memory`, and `Drop`. `disk_body_bytes == 0`. |
| Roster previews (`RosterEntry.last_preview`) | Bounded RAM only | Zeroized on overwrite, eviction, and `clear_memory`. |
| Pending human approval drafts (`ApprovalRequest.draft_body`) | Bounded RAM only | Zeroized on eviction and `clear_memory`. Single-use approval requires exact `expected_body_sha256` binding. |
| Active E2EE keys & pairing code | RAM only | `ZeroizeOnDrop` on `EncryptedSession` and `PairingPayload`. |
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
- `state_snapshot` — return RAM stats (`disk_body_bytes: 0`), surfaced roster, messages for a conversation, and approvals
- `roster_filter` — filter surfaced conversations by `channel_id`, `ai_only`, `auto_surfaced_only`, `pending_approvals_only`, or `query`
- `approval_decide` — enforce single-use human approval with SHA-256 body binding and optional encrypted decision frame emission
- `clear_memory` — zeroize and wipe all RAM messages, previews, approvals, roster entries, and active session keys
- `sync_apply` / `export_metadata` — apply decrypted sync batches or export strictly non-secret `PersistedDeviceMetadata`

---

## 5. Build Prerequisites & Commands

### Shared Rust Core (macOS / Linux)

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
| `emo-mobile-core` formatting & lint (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`) | **Verified locally** | Passed with 0 warnings on `rustc 1.98.0` (`aarch64-apple-darwin`). |
| `emo-mobile-core` unit & E2E tests (`cargo test`) | **Verified locally** | **12/12 passed** (5 unit + 7 E2E: pairing validation, bidirectional X25519+ChaCha20-Poly1305 session, tamper/wrong-key/AAD/reflection/replay rejection, C-ABI FFI round-trip, roster auto-surface + `wecom`/`wechat` separation + bounded caps, SHA-256 single-use approval, zero-disk-body audit). |
| `emo-mobile-core` release footprint (`cargo build --release`) | **Verified locally** | `libemo_mobile_core.dylib`: **519,696 bytes (~507.5 KiB)**; `libemo_mobile_core.a`: **22,527,016 bytes (~21.48 MiB unlinked archive)**; `libemo_mobile_core.rlib`: **4,073,856 bytes (~3.89 MiB)**. |
| `emo-mobile-core` cross-target type/compile check (`aarch64-apple-ios`, `aarch64-linux-android`) | **Verified locally** | `cargo check --target aarch64-apple-ios` and `cargo check --target aarch64-linux-android` both passed cleanly with 0 warnings. |
| C-ABI header, Shell scripts, JSON/JSON5 manifests, Shared UI JS | **Verified locally** | `clang -fsyntax-only -Wall -Wextra -Werror emo_mobile_core.h`, `/bin/bash -n` on both scripts, `python3 -m json.tool` on all `.json`/`.json5` files, `node --check` on `mobile-bridge.js` and inline `index.html` script, `cargo fmt --check` on `tauri-mobile/src-tauri`. |
| iOS `.ipa` archive & device signing | **Awaiting `cargo-tauri` CLI & Apple signing** | Xcode 26.3 (`17C529`) and `aarch64-apple-ios` target are present, but `cargo-tauri` CLI and Apple Developer provisioning/signing are not configured on this build host. |
| Android `.apk` / `.aab` build & signing | **Awaiting Android SDK / NDK & `cargo-tauri`** | `ANDROID_HOME`, `NDK_HOME`, and `cargo-tauri` are not installed on this build host. |
| HarmonyOS NEXT `.hap` build & `aarch64-unknown-linux-ohos` `.so` linking | **Awaiting DevEco Studio / OHOS NDK & signing** | `aarch64-unknown-linux-ohos` target, `OHOS_NDK_HOME`, `hvigorw`, and HarmonyOS signing certs are not installed on this build host. |
