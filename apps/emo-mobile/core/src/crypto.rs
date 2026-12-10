//! End-to-end encrypted mobile-desktop transport using pure-Rust audited primitives:
//! - X25519 Elliptic-Curve Diffie-Hellman (`x25519-dalek`)
//! - HKDF-SHA256 directional key schedule (`hkdf` + `sha2`)
//! - ChaCha20-Poly1305 AEAD (`chacha20poly1305`)
//! - Automatic secret zeroization on drop (`zeroize`)

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use rand_core::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Current wire envelope version for encrypted mobile frames.
pub const FRAME_VERSION: u8 = 1;

/// Maximum plaintext frame size accepted (1 MiB) to bound RAM usage on mobile devices.
pub const MAX_FRAME_PLAINTEXT_BYTES: usize = 1024 * 1024;

/// Maximum sliding window depth for out-of-order frames before rejecting as too old/replayed.
const REPLAY_WINDOW_SIZE: u64 = 64;

const DOMAIN_SALT_LABEL: &[u8] = b"emo-mobile-e2ee-v1";
const INFO_M2D_KEY: &[u8] = b"emo-v1/m2d/chacha20poly1305-key";
const INFO_D2M_KEY: &[u8] = b"emo-v1/d2m/chacha20poly1305-key";
const INFO_M2D_NONCE: &[u8] = b"emo-v1/m2d/nonce-prefix";
const INFO_D2M_NONCE: &[u8] = b"emo-v1/d2m/nonce-prefix";
const INFO_SESSION_ID: &[u8] = b"emo-v1/session-id";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CryptoError {
    #[error("non-contributory X25519 shared secret (weak or all-zero peer key)")]
    WeakPeerKey,
    #[error("invalid secret key encoding (expected 32 bytes)")]
    InvalidSecretKey,
    #[error("HKDF key derivation failed")]
    KeyDerivationFailed,
    #[error("plaintext exceeds maximum frame size ({MAX_FRAME_PLAINTEXT_BYTES} bytes)")]
    PlaintextTooLarge,
    #[error("transmit sequence counter exhausted; re-key required")]
    NonceExhausted,
    #[error("unsupported frame version {0}; expected {FRAME_VERSION}")]
    UnsupportedFrameVersion(u8),
    #[error("frame session_id mismatch")]
    SessionMismatch,
    #[error("unexpected frame direction (possible reflection attack)")]
    DirectionMismatch,
    #[error("invalid nonce encoding or mismatch with frame sequence")]
    NonceMismatch,
    #[error("frame sequence {0} rejected as replayed or outside sliding window")]
    ReplayedFrame(u64),
    #[error("invalid ciphertext base64 encoding")]
    InvalidCiphertextEncoding,
    #[error("AEAD encryption failed")]
    EncryptionFailed,
    #[error("AEAD authentication failed (tampered frame, wrong key, or AAD mismatch)")]
    AuthenticationFailed,
}

/// Endpoint role in the paired mobile <-> desktop encrypted session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    Mobile,
    Desktop,
}

/// Logical direction of an encrypted envelope, bound into AAD and key selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameDirection {
    MobileToDesktop,
    DesktopToMobile,
}

impl FrameDirection {
    fn as_aad_tag(self) -> &'static [u8] {
        match self {
            Self::MobileToDesktop => b"m2d",
            Self::DesktopToMobile => b"d2m",
        }
    }
}

/// Ephemeral or device-bound X25519 keypair whose secret bytes are zeroized on drop.
pub struct X25519Keypair {
    secret: StaticSecret,
    public: PublicKey,
}

impl X25519Keypair {
    /// Generate a fresh X25519 keypair from OS CSPRNG (`getrandom`).
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    /// Reconstruct a keypair from exact 32-byte secret material (zeroized after import).
    pub fn from_secret_bytes(mut bytes: [u8; 32]) -> Result<Self, CryptoError> {
        if bytes.iter().all(|&b| b == 0) {
            return Err(CryptoError::InvalidSecretKey);
        }
        let secret = StaticSecret::from(bytes);
        bytes.zeroize();
        let public = PublicKey::from(&secret);
        Ok(Self { secret, public })
    }

    /// Return the 32-byte X25519 public key.
    pub fn public_bytes(&self) -> [u8; 32] {
        self.public.to_bytes()
    }

    /// Return the URL-safe base64 representation of the public key.
    pub fn public_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.public.as_bytes())
    }

    pub(crate) fn secret(&self) -> &StaticSecret {
        &self.secret
    }
}

impl std::fmt::Debug for X25519Keypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X25519Keypair")
            .field("public_b64", &self.public_b64())
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

/// Wire-format authenticated message envelope transmitted between mobile and desktop.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EncryptedFrame {
    pub version: u8,
    pub session_id: String,
    pub direction: FrameDirection,
    pub seq: u64,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

/// Sliding 64-slot replay window preventing duplicate frame acceptance while tolerating
/// modest packet reordering.
#[derive(Debug, Default, Clone)]
struct ReplayWindow {
    initialized: bool,
    max_seq: u64,
    /// Bit 0 corresponds to `max_seq`, bit `k` corresponds to `max_seq - k`.
    bitmap: u64,
}

impl ReplayWindow {
    fn check(&self, seq: u64) -> Result<(), CryptoError> {
        if !self.initialized {
            return Ok(());
        }
        if seq > self.max_seq {
            return Ok(());
        }
        let delta = self.max_seq - seq;
        if delta >= REPLAY_WINDOW_SIZE {
            return Err(CryptoError::ReplayedFrame(seq));
        }
        if (self.bitmap & (1u64 << delta)) != 0 {
            return Err(CryptoError::ReplayedFrame(seq));
        }
        Ok(())
    }

    fn record(&mut self, seq: u64) {
        if !self.initialized {
            self.initialized = true;
            self.max_seq = seq;
            self.bitmap = 1;
            return;
        }
        if seq > self.max_seq {
            let shift = seq - self.max_seq;
            if shift >= REPLAY_WINDOW_SIZE {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.max_seq = seq;
        } else {
            let delta = self.max_seq - seq;
            if delta < REPLAY_WINDOW_SIZE {
                self.bitmap |= 1u64 << delta;
            }
        }
    }
}

/// Active bidirectional E2EE session state.
///
/// All directional AEAD keys and nonce prefixes are automatically zeroized on drop.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct EncryptedSession {
    #[zeroize(skip)]
    role: SessionRole,
    session_id: String,
    tx_key: [u8; 32],
    rx_key: [u8; 32],
    tx_nonce_prefix: [u8; 4],
    rx_nonce_prefix: [u8; 4],
    #[zeroize(skip)]
    tx_seq: u64,
    #[zeroize(skip)]
    rx_replay: ReplayWindow,
}

impl std::fmt::Debug for EncryptedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptedSession")
            .field("role", &self.role)
            .field("session_id", &self.session_id)
            .field("tx_seq", &self.tx_seq)
            .field("keys", &"[REDACTED]")
            .finish()
    }
}

impl EncryptedSession {
    /// Derive a bidirectional ChaCha20-Poly1305 session from local X25519 keypair,
    /// remote X25519 public key, and the shared short-lived pairing code.
    pub fn derive(
        local: &X25519Keypair,
        remote_public_bytes: [u8; 32],
        pairing_code: &str,
        role: SessionRole,
    ) -> Result<Self, CryptoError> {
        let remote_pub = PublicKey::from(remote_public_bytes);
        let shared = local.secret().diffie_hellman(&remote_pub);
        if !shared.was_contributory() {
            return Err(CryptoError::WeakPeerKey);
        }

        let local_pub_bytes = local.public_bytes();
        let (mobile_pub, desktop_pub) = match role {
            SessionRole::Mobile => (&local_pub_bytes, &remote_public_bytes),
            SessionRole::Desktop => (&remote_public_bytes, &local_pub_bytes),
        };

        // Bind both public keys and the short-lived pairing code into the HKDF salt.
        let mut salt_hasher = Sha256::new();
        salt_hasher.update(DOMAIN_SALT_LABEL);
        salt_hasher.update(mobile_pub);
        salt_hasher.update(desktop_pub);
        salt_hasher.update(pairing_code.as_bytes());
        let salt_bytes: [u8; 32] = salt_hasher.finalize().into();
        let salt = Zeroizing::new(salt_bytes);

        let hk = Hkdf::<Sha256>::new(Some(&salt[..]), shared.as_bytes());

        let mut m2d_key = Zeroizing::new([0u8; 32]);
        let mut d2m_key = Zeroizing::new([0u8; 32]);
        let mut m2d_nonce = Zeroizing::new([0u8; 4]);
        let mut d2m_nonce = Zeroizing::new([0u8; 4]);
        let mut session_id_raw = [0u8; 16];

        hk.expand(INFO_M2D_KEY, m2d_key.as_mut())
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        hk.expand(INFO_D2M_KEY, d2m_key.as_mut())
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        hk.expand(INFO_M2D_NONCE, m2d_nonce.as_mut())
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        hk.expand(INFO_D2M_NONCE, d2m_nonce.as_mut())
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        hk.expand(INFO_SESSION_ID, &mut session_id_raw)
            .map_err(|_| CryptoError::KeyDerivationFailed)?;

        let (tx_key, rx_key, tx_nonce_prefix, rx_nonce_prefix) = match role {
            SessionRole::Mobile => (*m2d_key, *d2m_key, *m2d_nonce, *d2m_nonce),
            SessionRole::Desktop => (*d2m_key, *m2d_key, *d2m_nonce, *m2d_nonce),
        };

        Ok(Self {
            role,
            session_id: hex::encode(session_id_raw),
            tx_key,
            rx_key,
            tx_nonce_prefix,
            rx_nonce_prefix,
            tx_seq: 0,
            rx_replay: ReplayWindow::default(),
        })
    }

    pub fn role(&self) -> SessionRole {
        self.role
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn next_tx_seq(&self) -> u64 {
        self.tx_seq
    }

    fn tx_direction(&self) -> FrameDirection {
        match self.role {
            SessionRole::Mobile => FrameDirection::MobileToDesktop,
            SessionRole::Desktop => FrameDirection::DesktopToMobile,
        }
    }

    fn rx_direction(&self) -> FrameDirection {
        match self.role {
            SessionRole::Mobile => FrameDirection::DesktopToMobile,
            SessionRole::Desktop => FrameDirection::MobileToDesktop,
        }
    }

    /// Encrypt and authenticate a plaintext payload into an `EncryptedFrame`.
    pub fn encrypt(
        &mut self,
        plaintext: &[u8],
        aad_context: &[u8],
    ) -> Result<EncryptedFrame, CryptoError> {
        if plaintext.len() > MAX_FRAME_PLAINTEXT_BYTES {
            return Err(CryptoError::PlaintextTooLarge);
        }
        if self.tx_seq == u64::MAX {
            return Err(CryptoError::NonceExhausted);
        }

        let seq = self.tx_seq;
        let direction = self.tx_direction();
        let nonce_bytes = build_nonce(self.tx_nonce_prefix, seq);
        let aad = build_aad(&self.session_id, direction, seq, aad_context);

        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.tx_key));
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptionFailed)?;

        self.tx_seq += 1;

        Ok(EncryptedFrame {
            version: FRAME_VERSION,
            session_id: self.session_id.clone(),
            direction,
            seq,
            nonce_b64: URL_SAFE_NO_PAD.encode(nonce_bytes),
            ciphertext_b64: URL_SAFE_NO_PAD.encode(ciphertext),
        })
    }

    /// Verify and decrypt an inbound `EncryptedFrame`.
    ///
    /// Rejects tampered ciphertexts, wrong keys, AAD mismatches, reflected directions,
    /// mismatched nonces, and replayed sequence numbers.
    pub fn decrypt(
        &mut self,
        frame: &EncryptedFrame,
        aad_context: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        if frame.version != FRAME_VERSION {
            return Err(CryptoError::UnsupportedFrameVersion(frame.version));
        }
        if !bool::from(
            frame
                .session_id
                .as_bytes()
                .ct_eq(self.session_id.as_bytes()),
        ) {
            return Err(CryptoError::SessionMismatch);
        }
        let expected_dir = self.rx_direction();
        if frame.direction != expected_dir {
            return Err(CryptoError::DirectionMismatch);
        }

        let expected_nonce = build_nonce(self.rx_nonce_prefix, frame.seq);
        let provided_nonce = URL_SAFE_NO_PAD
            .decode(frame.nonce_b64.trim())
            .map_err(|_| CryptoError::NonceMismatch)?;
        if provided_nonce.len() != 12 || !bool::from(provided_nonce.ct_eq(&expected_nonce)) {
            return Err(CryptoError::NonceMismatch);
        }

        self.rx_replay.check(frame.seq)?;

        let ciphertext = URL_SAFE_NO_PAD
            .decode(frame.ciphertext_b64.trim())
            .map_err(|_| CryptoError::InvalidCiphertextEncoding)?;
        let aad = build_aad(&self.session_id, frame.direction, frame.seq, aad_context);

        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.rx_key));
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&expected_nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::AuthenticationFailed)?;

        // Commit sequence to replay window ONLY after Poly1305 authentication passes.
        self.rx_replay.record(frame.seq);
        Ok(Zeroizing::new(plaintext))
    }
}

fn build_nonce(prefix: [u8; 4], seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&prefix);
    nonce[4..].copy_from_slice(&seq.to_be_bytes());
    nonce
}

fn build_aad(session_id: &str, direction: FrameDirection, seq: u64, aad_context: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(32 + session_id.len() + aad_context.len());
    aad.extend_from_slice(b"emo-frame-v1\0");
    aad.extend_from_slice(session_id.as_bytes());
    aad.push(0);
    aad.extend_from_slice(direction.as_aad_tag());
    aad.push(0);
    aad.extend_from_slice(&seq.to_be_bytes());
    aad.push(0);
    aad.extend_from_slice(aad_context);
    aad
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_all_zero_weak_peer_key() {
        let local = X25519Keypair::generate();
        let err = EncryptedSession::derive(&local, [0u8; 32], "CODE-123456", SessionRole::Mobile)
            .unwrap_err();
        assert_eq!(err, CryptoError::WeakPeerKey);
    }

    #[test]
    fn replay_window_rejects_frames_older_than_64() {
        let m = X25519Keypair::generate();
        let d = X25519Keypair::generate();
        let mut ms =
            EncryptedSession::derive(&m, d.public_bytes(), "WIN-123456", SessionRole::Mobile)
                .unwrap();
        let mut ds =
            EncryptedSession::derive(&d, m.public_bytes(), "WIN-123456", SessionRole::Desktop)
                .unwrap();

        let old_frame = ms.encrypt(b"seq0", b"").unwrap();
        let mut latest = None;
        for i in 1..=65 {
            latest = Some(ms.encrypt(format!("seq{i}").as_bytes(), b"").unwrap());
        }
        ds.decrypt(latest.as_ref().unwrap(), b"").unwrap();
        assert!(matches!(
            ds.decrypt(&old_frame, b""),
            Err(CryptoError::ReplayedFrame(0))
        ));
    }
}
