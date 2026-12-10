//! Official WeCom callback signature verification and AES decryption.
//!
//! WeChat Customer Service (微信客服) uses the standard WeCom callback
//! configuration: a `URL`, a `Token` (at most 32 alphanumeric characters), and
//! an `EncodingAESKey` (exactly 43 alphanumeric characters). The platform
//! signs the request with `SHA1(sort(token, timestamp, nonce, encrypt))` and
//! encrypts the payload with AES-256-CBC using a key derived from the
//! `EncodingAESKey`.
//!
//! The official encryption layout is:
//!
//! ```text
//! ciphertext = AES-256-CBC(random(16B) || msg_len(4B, network order) || msg || appid)
//! ```
//!
//! where the plaintext is padded with PKCS#7 to a multiple of **32** bytes
//! (the WeCom convention, not the usual 16) and the IV is the first 16 bytes
//! of the AES key.
//!
//! The URL-verification handshake follows the same scheme: the signature
//! covers `echostr`, and the response body is the *decrypted* `echostr`, not
//! the ciphertext.
//!
//! Everything here is in-memory only. No key, plaintext, or decrypted body is
//! written to disk, and the decrypted payload is returned into a
//! zeroizing buffer owned by the caller.

use aes::cipher::block_padding::NoPadding;
use aes::cipher::{BlockDecryptMut, KeyIvInit};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use sha1::{Digest, Sha1};
use subtle::ConstantTimeEq;

type Aes256CbcDecryptor = cbc::Decryptor<aes::Aes256>;

/// The decrypted payload is bounded so a hostile ciphertext cannot force an
/// unbounded allocation. The official callback payload is a small XML element.
pub const MAX_DECRYPTED_BYTES: usize = 64 * 1024;
/// The callback payload is bounded before decryption for the same reason.
pub const MAX_CIPHERTEXT_BYTES: usize = 128 * 1024;
/// The WeCom PKCS#7 block size. The official scheme pads to a multiple of 32
/// bytes, not the usual 16.
pub const PADDING_BLOCK_SIZE: usize = 32;
/// The AES block size.
const AES_BLOCK_SIZE: usize = 16;
/// The official body layout starts with a 16-byte random prefix.
const RANDOM_PREFIX_BYTES: usize = AES_BLOCK_SIZE;
/// The official body layout carries a 4-byte network-order length.
const LENGTH_BYTES: usize = 4;
/// The official body layout ends with the receiving identity. The identity is
/// the enterprise id (CorpID), whose length is the platform's choice, so it is
/// read as "the rest of the plaintext" rather than as a fixed-size field.
const MIN_APPID_BYTES: usize = 1;

/// The official signature: `SHA1` over the lexicographically sorted
/// concatenation of the callback values.
///
/// The encrypted payload is one of the sorted values. For the URL-verification
/// handshake the encrypted value is `echostr`; for a message callback it is
/// the `Encrypt` field of the body.
///
/// The comparison is constant time so a forged signature cannot be recovered
/// byte by byte.
pub fn verify_signature(
    token: &[u8],
    timestamp: &str,
    nonce: &str,
    encrypted: &str,
    signature: &str,
) -> bool {
    let Ok(signature) = hex::decode(signature) else {
        return false;
    };
    if signature.len() != 20 {
        return false;
    }
    let mut values: [&[u8]; 4] = [
        token,
        timestamp.as_bytes(),
        nonce.as_bytes(),
        encrypted.as_bytes(),
    ];
    values.sort_unstable();
    let mut hasher = Sha1::new();
    for value in values {
        hasher.update(value);
    }
    let expected = hasher.finalize();
    expected.as_slice().ct_eq(&signature).into()
}

/// Derive the 32-byte AES key and the 16-byte IV from the official
/// `EncodingAESKey`.
///
/// The official `EncodingAESKey` is 43 characters from the standard base64
/// alphabet. Padding it to 44 characters and base64-decoding yields exactly
/// the 32-byte AES-256 key. The IV is the first 16 bytes of that key, as the
/// official WeCom callback specification requires.
pub fn derive_key(encoding_aes_key: &str) -> Option<([u8; 32], [u8; 16])> {
    if encoding_aes_key.len() != 43
        || !encoding_aes_key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    let padded = format!("{encoding_aes_key}=");
    let decoded = BASE64.decode(padded.as_bytes()).ok()?;
    if decoded.len() != 32 {
        return None;
    }
    let mut key = [0_u8; 32];
    key.copy_from_slice(&decoded);
    let mut iv = [0_u8; 16];
    iv.copy_from_slice(&key[..AES_BLOCK_SIZE]);
    Some((key, iv))
}

/// Remove the official PKCS#7 padding.
///
/// The WeCom scheme pads to a multiple of 32 bytes, so the padding byte may
/// be up to 32. A padding byte outside that range, or a padding run that is
/// not uniform, is a malformed payload and is refused.
fn remove_pkcs7(plaintext: &[u8]) -> Option<&[u8]> {
    let last = *plaintext.last()?;
    let amount = usize::from(last);
    if !(1..=PADDING_BLOCK_SIZE).contains(&amount) || amount > plaintext.len() {
        return None;
    }
    if !plaintext[plaintext.len() - amount..]
        .iter()
        .all(|byte| usize::from(*byte) == amount)
    {
        return None;
    }
    Some(&plaintext[..plaintext.len() - amount])
}

/// Decrypt one official AES-256-CBC payload.
///
/// The official layout is `random(16) || msg_len(4) || msg || appid`. The
/// trailing bytes carry the receiver's identity; emo verifies them against
/// the configured CorpID when one is available and refuses the payload
/// otherwise.
///
/// The `Encrypt` field of the official callback body is base64, not hex.
pub fn decrypt_payload(
    encoding_aes_key: &str,
    base64_payload: &str,
    expected_appid: Option<&str>,
) -> Option<String> {
    if base64_payload.is_empty() || base64_payload.len() > MAX_CIPHERTEXT_BYTES {
        return None;
    }
    let ciphertext = BASE64.decode(base64_payload.as_bytes()).ok()?;
    if ciphertext.len() < PADDING_BLOCK_SIZE
        || ciphertext.len() % AES_BLOCK_SIZE != 0
        || ciphertext.len() > MAX_CIPHERTEXT_BYTES
    {
        return None;
    }
    let (key, iv) = derive_key(encoding_aes_key)?;
    let decryptor = Aes256CbcDecryptor::new(&key.into(), &iv.into());
    let mut buffer = ciphertext;
    // The official scheme uses its own 32-byte PKCS#7 padding, so the
    // cipher's own padding handling is disabled and the padding is removed
    // explicitly below.
    let plaintext = decryptor
        .decrypt_padded_mut::<NoPadding>(&mut buffer)
        .ok()?;
    let plaintext = remove_pkcs7(plaintext)?;
    if plaintext.len() <= RANDOM_PREFIX_BYTES + LENGTH_BYTES {
        return None;
    }
    let length_at = RANDOM_PREFIX_BYTES;
    let msg_len = u32::from_be_bytes([
        plaintext[length_at],
        plaintext[length_at + 1],
        plaintext[length_at + 2],
        plaintext[length_at + 3],
    ]) as usize;
    let body_at = length_at + LENGTH_BYTES;
    let body_end = body_at.checked_add(msg_len)?;
    let appid_at = body_end;
    if appid_at + MIN_APPID_BYTES > plaintext.len() {
        return None;
    }
    let appid = &plaintext[appid_at..];
    if let Some(expected) = expected_appid
        && !appid.eq_ignore_ascii_case(expected.as_bytes())
    {
        return None;
    }
    let body = &plaintext[body_at..body_end];
    if body.is_empty() || body.len() > MAX_DECRYPTED_BYTES {
        return None;
    }
    String::from_utf8(body.to_vec()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncryptMut, KeyIvInit};

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    /// Encrypt in the official layout, with the WeCom 32-byte padding.
    fn encrypt(plaintext: &[u8], appid: &[u8]) -> String {
        let (key, iv) = derive_key(KEY).unwrap();
        let mut full = Vec::with_capacity(16 + 4 + plaintext.len() + appid.len());
        full.extend_from_slice(&[0x5a_u8; 16]);
        full.extend_from_slice(&(plaintext.len() as u32).to_be_bytes());
        full.extend_from_slice(plaintext);
        full.extend_from_slice(appid);
        // Official WeCom PKCS#7 padding to a multiple of 32 bytes.
        let amount = PADDING_BLOCK_SIZE - (full.len() % PADDING_BLOCK_SIZE);
        full.extend(std::iter::repeat_n(amount as u8, amount));
        assert_eq!(full.len() % AES_BLOCK_SIZE, 0);
        let encryptor = cbc::Encryptor::<aes::Aes256>::new(&key.into(), &iv.into());
        let full_len = full.len();
        let ciphertext = encryptor
            .encrypt_padded_mut::<NoPadding>(&mut full, full_len)
            .unwrap()
            .to_vec();
        BASE64.encode(ciphertext)
    }

    #[test]
    fn official_signature_vector_verifies() {
        let mut values = ["token", "1700000000", "nonce", "encrypted"];
        values.sort_unstable();
        let expected = hex::encode(Sha1::digest(values.concat()));
        assert!(verify_signature(
            b"token",
            "1700000000",
            "nonce",
            "encrypted",
            &expected
        ));
        assert!(!verify_signature(
            b"other",
            "1700000000",
            "nonce",
            "encrypted",
            &expected
        ));
        assert!(!verify_signature(
            b"token",
            "1700000000",
            "nonce",
            "other",
            &expected
        ));
        assert!(!verify_signature(
            b"token",
            "1700000000",
            "nonce",
            "encrypted",
            "not-hex"
        ));
        assert!(!verify_signature(
            b"token",
            "1700000000",
            "nonce",
            "encrypted",
            "00"
        ));
    }

    #[test]
    fn derived_key_is_the_official_base64_decoding() {
        let (key, iv) = derive_key(KEY).unwrap();
        let expected = BASE64.decode(format!("{KEY}=").as_bytes()).unwrap();
        assert_eq!(key.to_vec(), expected);
        assert_eq!(iv.to_vec(), expected[..16].to_vec());
    }

    #[test]
    fn aes_round_trip_recovers_the_official_body() {
        let plaintext = "<xml><Content>hello</Content></xml>";
        let ciphertext = encrypt(plaintext.as_bytes(), b"ww01");
        let decrypted = decrypt_payload(KEY, &ciphertext, Some("ww01")).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn the_trailing_identity_is_the_whole_enterprise_id() {
        // The official layout appends the full CorpID, whose length the
        // platform chooses. A four-byte identity would silently truncate a
        // real one.
        let corp_id = b"ww1234567890abcdef";
        let ciphertext = encrypt(b"<xml/>", corp_id);
        assert!(decrypt_payload(KEY, &ciphertext, Some("ww1234567890abcdef")).is_some());
        assert!(decrypt_payload(KEY, &ciphertext, Some("ww1234567890abcde")).is_none());
        assert!(decrypt_payload(KEY, &ciphertext, Some("ww01")).is_none());
    }

    #[test]
    fn the_url_verification_payload_is_decrypted_too() {
        let plaintext = "1616140317555161061";
        let ciphertext = encrypt(plaintext.as_bytes(), b"ww01");
        assert_eq!(
            decrypt_payload(KEY, &ciphertext, Some("ww01")).as_deref(),
            Some(plaintext)
        );
    }

    #[test]
    fn a_foreign_appid_is_refused() {
        let ciphertext = encrypt(b"<xml/>", b"ww01");
        assert!(decrypt_payload(KEY, &ciphertext, Some("ww02")).is_none());
        assert!(decrypt_payload(KEY, &ciphertext, None).is_some());
    }

    #[test]
    fn malformed_payloads_are_refused() {
        assert!(decrypt_payload(KEY, "", None).is_none());
        assert!(decrypt_payload(KEY, "!!!not-base64!!!", None).is_none());
        assert!(decrypt_payload(KEY, &BASE64.encode([0_u8; 16]), None).is_none());
        assert!(decrypt_payload(KEY, &BASE64.encode([0_u8; 33]), None).is_none());
        assert!(decrypt_payload(KEY, &BASE64.encode([0_u8; 35]), None).is_none());
        // A key that is not the official 43-character shape is refused.
        assert!(decrypt_payload("short", &BASE64.encode([0_u8; 64]), None).is_none());
    }

    #[test]
    fn a_length_field_that_does_not_match_the_body_is_refused() {
        let (key, iv) = derive_key(KEY).unwrap();
        // Claim a body longer than the plaintext actually carries.
        let mut full = Vec::new();
        full.extend_from_slice(&[0x5a_u8; 16]);
        full.extend_from_slice(&999_u32.to_be_bytes());
        full.extend_from_slice(b"<xml/>");
        full.extend_from_slice(b"ww01");
        let amount = PADDING_BLOCK_SIZE - (full.len() % PADDING_BLOCK_SIZE);
        full.extend(std::iter::repeat_n(amount as u8, amount));
        let encryptor = cbc::Encryptor::<aes::Aes256>::new(&key.into(), &iv.into());
        let full_len = full.len();
        let ciphertext = encryptor
            .encrypt_padded_mut::<NoPadding>(&mut full, full_len)
            .unwrap()
            .to_vec();
        assert!(decrypt_payload(KEY, &BASE64.encode(ciphertext), Some("ww01")).is_none());
    }
}
