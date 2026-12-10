//! `emo-mobile-core` — 100% shared Rust core for emo mobile clients on
//! iOS (`aarch64-apple-ios`), Android (`aarch64-linux-android`), and
//! HarmonyOS NEXT (`aarch64-unknown-linux-ohos`).
//!
//! # Core Guarantees
//! - **End-to-End Encryption**: X25519 key agreement, HKDF-SHA256 directional key derivation,
//!   and ChaCha20-Poly1305 AEAD with monotonic nonces, AAD header binding, replay protection,
//!   and automatic `ZeroizeOnDrop` on all key material.
//! - **Zero-Disk-Body**: All live messages, previews, and pending approval drafts live strictly
//!   in bounded RAM ring buffers and are zeroized on eviction or `clear_memory`. Only non-secret
//!   pairing metadata (`PersistedDeviceMetadata`) may cross the disk/preferences boundary.
//! - **Unified JSON-RPC + C-ABI Surface**: One command dispatcher (`handle_bridge_request`)
//!   powers Tauri v2 Mobile (`invoke`) and HarmonyOS NEXT (`ArkWeb` `javaScriptProxy` + NAPI).

pub mod bridge;
pub mod crypto;
pub mod ffi;
pub mod pairing;
pub mod state;
pub mod transport;

pub use bridge::{MobileEngine, handle_bridge_request};
pub use crypto::{
    CryptoError, EncryptedFrame, EncryptedSession, FrameDirection, SessionRole, X25519Keypair,
};
pub use ffi::{emo_mobile_dispatch_json, emo_mobile_free_string, emo_mobile_version};
pub use pairing::{
    PairingError, PairingPayload, PairingPreview, PersistedDeviceMetadata, compute_key_fingerprint,
    decode_public_key, encode_key_b64, format_pairing_uri, parse_pairing_uri,
};
pub use state::{
    ApprovalDecision, ApprovalReceipt, ApprovalRequest, ApprovalStatus, ClientState,
    IncomingApprovalInput, IncomingMessageInput, LiveMessage, MemoryStats, MessageDirection,
    RosterEntry, RosterFilter, RosterSource, StateError, StateLimits, StateSnapshot,
    canonical_channel_badge, read_metadata_only_file, sha256_hex, write_metadata_only_file,
};
pub use transport::{MOBILE_TRANSPORT_AAD, MobileTransportClient, TransportError};
