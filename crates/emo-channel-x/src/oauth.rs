//! OAuth 2.0 Authorization Code with PKCE for the X user context.
//!
//! This module only *builds and verifies* the authorization request and the
//! token exchange request. It never performs a network call, never stores a
//! token, and never logs one. The owner completes the browser consent step
//! out of band and hands the resulting credential to emo through the daemon
//! environment.
//!
//! Facts used here come from the official X API documentation:
//!
//! - Authorization endpoint: `https://x.com/i/oauth2/authorize`
//! - Token endpoint: `https://api.x.com/2/oauth2/token`
//! - Revocation endpoint: `https://api.x.com/2/oauth2/revoke`
//! - Token exchange form fields: `grant_type`, `code`, `client_id`,
//!   `redirect_uri`, `code_verifier`
//! - PKCE challenge method: `S256`

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL};
use emo_core::EmoError;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::config::{AUTHORIZE_URL, SCOPES};

/// A one-time PKCE verifier/challenge pair.
pub struct PkcePair {
    verifier: Zeroizing<String>,
    challenge: String,
}

impl PkcePair {
    /// Generate a fresh PKCE pair.
    ///
    /// The verifier is 32 random bytes encoded as unpadded base64url, which
    /// satisfies the RFC 7636 requirement that the verifier be 43-128
    /// characters long.
    pub fn generate() -> Self {
        let verifier = random_oauth_value();
        let challenge = challenge_for(&verifier);
        Self {
            verifier,
            challenge,
        }
    }

    /// Build a pair from an existing verifier. Used by tests and by a caller
    /// that persisted its own verifier.
    pub fn from_verifier(verifier: impl Into<String>) -> Result<Self, EmoError> {
        let verifier = Zeroizing::new(verifier.into());
        if !is_valid_unreserved(&verifier, 43, 128) {
            return Err(EmoError::InvalidInput(
                "PKCE code verifier must be 43-128 unreserved characters".into(),
            ));
        }
        let challenge = challenge_for(&verifier);
        Ok(Self {
            verifier,
            challenge,
        })
    }

    pub fn verifier(&self) -> &str {
        self.verifier.as_str()
    }

    pub fn challenge(&self) -> &str {
        &self.challenge
    }
}

impl std::fmt::Debug for PkcePair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PkcePair")
            .field("verifier", &"<redacted>")
            .field("challenge", &self.challenge)
            .finish()
    }
}

/// S256 challenge: `BASE64URL(SHA256(code_verifier))`, unpadded.
pub fn challenge_for(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    BASE64_URL.encode(digest)
}

/// Generate a fresh, unpredictable OAuth `state` value.
///
/// `state` is not a bearer credential, but it must still be unguessable and
/// must be checked exactly by the callback receiver before code exchange.
pub fn generate_state() -> Zeroizing<String> {
    random_oauth_value()
}

fn random_oauth_value() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0_u8; 32]);
    rand::rng().fill_bytes(bytes.as_mut_slice());
    Zeroizing::new(BASE64_URL.encode(bytes.as_slice()))
}

/// Constant-time OAuth `state` validation for the callback receiver.
pub fn state_matches(expected: &str, received: &str) -> bool {
    !expected.is_empty()
        && expected.len() == received.len()
        && bool::from(expected.as_bytes().ct_eq(received.as_bytes()))
}

fn is_valid_unreserved(value: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&value.len())
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || byte == b'-'
                || byte == b'.'
                || byte == b'_'
                || byte == b'~'
        })
}

/// The exact scope string this adapter requests, space separated.
pub fn scope_string() -> String {
    SCOPES.join(" ")
}

/// Build the official authorization URL for a user-context consent step.
///
/// `state` is echoed by X in the redirect and must be checked by the caller
/// before the code is exchanged.
pub fn authorize_url(
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
) -> Result<String, EmoError> {
    let redirect = url::Url::parse(redirect_uri)
        .map_err(|_| EmoError::InvalidInput("X redirect URI is invalid".into()))?;
    if client_id.is_empty()
        || redirect.username() != ""
        || redirect.password().is_some()
        || redirect.host_str().is_none()
        || redirect.fragment().is_some()
        || !matches!(redirect.scheme(), "http" | "https")
        || !is_valid_unreserved(challenge, 43, 128)
        || state.is_empty()
    {
        return Err(EmoError::InvalidInput(
            "X authorization needs a client id, safe redirect URI, S256 challenge, and state"
                .into(),
        ));
    }
    let mut url = url::Url::parse(AUTHORIZE_URL)
        .map_err(|_| EmoError::InvalidInput("X authorize URL is invalid".into()))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", &scope_string())
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url.to_string())
}

/// The exact form body of the authorization-code token exchange.
///
/// The authorization code and PKCE verifier are secrets. They are kept in
/// zeroizing strings and are only exposed as borrowed form fields for the
/// caller's immediate HTTPS request.
pub struct TokenExchangeForm {
    code: Zeroizing<String>,
    client_id: Zeroizing<String>,
    redirect_uri: Zeroizing<String>,
    code_verifier: Zeroizing<String>,
}

impl TokenExchangeForm {
    /// Borrow the documented form fields for an immediate token request.
    pub fn pairs(&self) -> [(&str, &str); 5] {
        [
            ("grant_type", "authorization_code"),
            ("code", self.code.as_str()),
            ("client_id", self.client_id.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("code_verifier", self.code_verifier.as_str()),
        ]
    }
}

impl std::fmt::Debug for TokenExchangeForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenExchangeForm")
            .field("code", &"<redacted>")
            .field("client_id", &self.client_id)
            .field("redirect_uri", &self.redirect_uri)
            .field("code_verifier", &"<redacted>")
            .finish()
    }
}

/// Build the official authorization-code token exchange form.
///
/// The `code_verifier` must be the verifier whose challenge was sent in the
/// authorization request.
pub fn token_exchange_form(
    code: &str,
    client_id: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<TokenExchangeForm, EmoError> {
    if code.is_empty()
        || client_id.is_empty()
        || redirect_uri.is_empty()
        || !is_valid_unreserved(code_verifier, 43, 128)
    {
        return Err(EmoError::InvalidInput(
            "X token exchange needs a code, client id, redirect uri, and a valid PKCE verifier"
                .into(),
        ));
    }
    Ok(TokenExchangeForm {
        code: Zeroizing::new(code.to_owned()),
        client_id: Zeroizing::new(client_id.to_owned()),
        redirect_uri: Zeroizing::new(redirect_uri.to_owned()),
        code_verifier: Zeroizing::new(code_verifier.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_is_the_documented_s256_value() {
        // RFC 7636 appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            challenge_for(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generated_verifier_is_within_the_rfc_range() {
        let pair = PkcePair::generate();
        let verifier = pair.verifier();
        assert!((43..=128).contains(&verifier.len()));
        assert!(verifier.bytes().all(|byte| byte.is_ascii_alphanumeric()
            || byte == b'-'
            || byte == b'.'
            || byte == b'_'
            || byte == b'~'));
        assert_eq!(pair.challenge(), challenge_for(verifier));
    }

    #[test]
    fn debug_output_never_shows_the_verifier() {
        let pair = PkcePair::from_verifier("A".repeat(43)).unwrap();
        let rendered = format!("{pair:?}");
        assert!(!rendered.contains(&"A".repeat(43)));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn invalid_verifiers_are_rejected() {
        assert!(PkcePair::from_verifier("short").is_err());
        assert!(PkcePair::from_verifier("A".repeat(43) + "!").is_err());
    }

    #[test]
    fn scopes_are_exactly_the_four_documented_dm_scopes() {
        assert_eq!(scope_string(), "dm.read dm.write tweet.read users.read");
        assert!(!scope_string().contains("offline.access"));
        assert!(!scope_string().contains("media.write"));
    }

    #[test]
    fn authorize_url_carries_the_documented_parameters() {
        let url = authorize_url(
            "client-1",
            "https://example.com/callback",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
            "state-value",
        )
        .unwrap();
        assert!(url.starts_with("https://x.com/i/oauth2/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=client-1"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("scope=dm.read+dm.write+tweet.read+users.read"));
        assert!(url.contains("state=state-value"));
    }

    #[test]
    fn oauth_state_is_fresh_and_checked_exactly() {
        let first = generate_state();
        let second = generate_state();
        assert_ne!(first.as_str(), second.as_str());
        assert!(state_matches(first.as_str(), first.as_str()));
        assert!(!state_matches(first.as_str(), second.as_str()));
        assert!(!state_matches("", ""));
    }

    #[test]
    fn token_exchange_form_uses_the_documented_fields() {
        let form = token_exchange_form(
            "code-1",
            "client-1",
            "https://example.com/cb",
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
        )
        .unwrap();
        let pairs = form.pairs();
        let names: Vec<&str> = pairs.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            vec![
                "grant_type",
                "code",
                "client_id",
                "redirect_uri",
                "code_verifier"
            ]
        );
        assert_eq!(pairs[0].1, "authorization_code");
        assert!(!format!("{form:?}").contains("code-1"));
        assert!(!format!("{form:?}").contains("dBjftJeZ4CVP"));
    }
}
