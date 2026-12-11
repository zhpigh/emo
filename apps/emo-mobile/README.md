# emo Mobile Clients

All `emo` mobile clients share a single Rust core ([`apps/emo-mobile/core/`](core/Cargo.toml)) and zero-framework adaptive UI ([`apps/emo-mobile/shared-ui/`](shared-ui/index.html)):

- **Zero-Disk Privacy**: Message bodies, previews, avatars, and approval drafts stay strictly in bounded RAM ring buffers inside Rust `emo-mobile-core` (`disk_body_bytes == 0`, `disk_avatar_bytes == 0`). On iOS, `WKWebView` uses `WKWebsiteDataStore.nonPersistent()` and `URLSessionConfiguration.ephemeral`. Only non-secret pairing metadata (endpoint URL, device key ID, desktop key fingerprint) may be stored in iOS Keychain.
- **Shared Rust E2EE Core**: X25519 + HKDF-SHA256 + ChaCha20-Poly1305 AEAD, pairing URI (`emo-pair://v1?...`) validation, live E2EE TCP transport, and SHA-256 approval binding are compiled once in `emo-mobile-core` and linked via C-ABI (`include/emo_mobile_core.h`).

## Native iOS App (`apps/emo-mobile/ios/`)

Thin native Swift/UIKit shell hosting `shared-ui/index.html` inside `WKWebView` (`.nonPersistent()`) and linking the shared Rust `libemo_mobile_core.a` staticlib (`EmoMobileCore.xcframework`):

- **Linked Rust C-ABI FFI**: `emo_mobile_dispatch_json`, `emo_mobile_parse_pairing_uri`, `emo_mobile_free_string`, `emo_mobile_version`, `emo_mobile_disk_body_bytes`.
- **Native Hardware & OS Entry**: Full-screen `AVFoundation` QR scanner (with torch toggle and Rust URI validation), `URLSessionConfiguration.ephemeral` LAN bridge (`NSAllowsLocalNetworking = YES`), `SFSafariViewController` for external links, dynamic Light/Dark status bar, safe-area layout, and subtle haptics.
- **No external iOS dependencies**: No CocoaPods, no SwiftPM packages, no Node.js. Plain `cargo` + `xcodebuild`.

### Prerequisites

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
```

### Build, Sign, Install & Launch on Physical iPhone

Connect a paired iPhone and run:

```sh
scripts/install-ios-device.sh
```

Useful flags & overrides:

```sh
# Build only for iOS Simulator (no code signing required)
scripts/install-ios-device.sh --sim-only

# Build & sign for physical iPhone without installing
scripts/install-ios-device.sh --build-only

# Override Apple Development Team ID or Bundle Identifier
EMO_IOS_TEAM_ID=YOUR_TEAM_ID EMO_IOS_BUNDLE_ID=com.example.emo scripts/install-ios-device.sh
```

> **Note (Personal Team signing):** On first install with a free Apple Personal Team certificate, trust your developer profile on iPhone via **Settings → General → VPN & Device Management** before launching `emo`.
