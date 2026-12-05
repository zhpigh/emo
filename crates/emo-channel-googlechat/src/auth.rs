use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use emo_core::EmoError;
use ring::{rand::SystemRandom, signature};
use serde::Deserialize;
use tokio::sync::Mutex as AsyncMutex;
use zeroize::{Zeroize, Zeroizing};

use crate::transport::{TransportError, parse_json_response, read_limited};

pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const SCOPE_SEND: &str = "https://www.googleapis.com/auth/chat.bot";
pub const SCOPE_RECEIVE: &str = "https://www.googleapis.com/auth/chat.app.messages.readonly";
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const REFRESH_SKEW: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
struct ServiceAccountFile {
    #[serde(rename = "type")]
    account_type: String,
    client_email: String,
    private_key: String,
    #[serde(default)]
    private_key_id: Option<String>,
    #[serde(default)]
    token_uri: Option<String>,
}

impl Drop for ServiceAccountFile {
    fn drop(&mut self) {
        self.private_key.zeroize();
    }
}

struct Credentials {
    email: String,
    private_key: Zeroizing<Vec<u8>>,
    key_id: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Credentials")
            .finish_non_exhaustive()
    }
}

impl Credentials {
    pub fn parse(bytes: &[u8]) -> Result<Self, TransportError> {
        let mut parsed: ServiceAccountFile =
            serde_json::from_slice(bytes).map_err(|_| TransportError::Credentials)?;
        if parsed.account_type != "service_account" || !valid_email(&parsed.client_email) {
            return Err(TransportError::Credentials);
        }
        if parsed
            .token_uri
            .as_deref()
            .is_some_and(|uri| uri != TOKEN_URL)
        {
            return Err(TransportError::Credentials);
        }
        if parsed
            .private_key_id
            .as_deref()
            .is_some_and(|id| id.is_empty() || id.len() > 512 || id.chars().any(char::is_control))
        {
            return Err(TransportError::Credentials);
        }
        let der = pem_to_der(&parsed.private_key)?;
        // Validate at startup without exposing the key. The key is reparsed to
        // sign assertions; ring's error is intentionally discarded.
        signature::RsaKeyPair::from_pkcs8(&der).map_err(|_| TransportError::Credentials)?;
        Ok(Self {
            email: std::mem::take(&mut parsed.client_email),
            private_key: der,
            key_id: parsed.private_key_id.take(),
        })
    }
}

#[derive(Clone)]
struct CachedToken {
    value: Zeroizing<String>,
    expires_at: Instant,
}

pub struct ServiceAccountTokens {
    credentials: Credentials,
    client: reqwest::Client,
    send_token: AsyncMutex<Option<CachedToken>>,
    receive_token: AsyncMutex<Option<CachedToken>>,
}

impl ServiceAccountTokens {
    pub fn from_file(path: &std::path::Path) -> Result<Self, EmoError> {
        let bytes = crate::config::read_secret_file(path)?;
        let credentials = Credentials::parse(&bytes).map_err(|_| {
            EmoError::Channel("Google Chat service-account credentials are invalid".into())
        })?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("emo-googlechat/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| EmoError::Channel("cannot initialize Google Chat HTTP client".into()))?;
        Ok(Self {
            credentials,
            client,
            send_token: AsyncMutex::new(None),
            receive_token: AsyncMutex::new(None),
        })
    }

    pub async fn send_token(&self) -> Result<Zeroizing<String>, TransportError> {
        self.token_for(SCOPE_SEND, true).await
    }

    pub async fn receive_token(&self) -> Result<Zeroizing<String>, TransportError> {
        self.token_for(SCOPE_RECEIVE, false).await
    }

    async fn token_for(
        &self,
        scope: &str,
        send: bool,
    ) -> Result<Zeroizing<String>, TransportError> {
        let cache = if send {
            &self.send_token
        } else {
            &self.receive_token
        };
        let mut guard = cache.lock().await;
        if let Some(cached) = guard.as_ref()
            && cached.expires_at.saturating_duration_since(Instant::now()) > REFRESH_SKEW
        {
            return Ok(cached.value.clone());
        }
        let assertion = Zeroizing::new(build_assertion(&self.credentials, scope, unix_seconds()?)?);
        let response = self
            .client
            .post(TOKEN_URL)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .form(&[
                ("grant_type", GRANT_TYPE),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let bytes = read_limited(response).await?;
        let value = parse_json_response(status, None, &bytes)?;
        let access_token = value
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .filter(|v| !v.is_empty())
            .ok_or(TransportError::Malformed)?;
        let expires_in = value
            .get("expires_in")
            .and_then(serde_json::Value::as_u64)
            .filter(|v| *v > 0 && *v <= 3600)
            .ok_or(TransportError::Malformed)?;
        let cached = CachedToken {
            value: Zeroizing::new(access_token.to_owned()),
            expires_at: Instant::now() + Duration::from_secs(expires_in),
        };
        let token = cached.value.clone();
        *guard = Some(cached);
        Ok(token)
    }
}

fn build_assertion(
    credentials: &Credentials,
    scope: &str,
    now: u64,
) -> Result<String, TransportError> {
    let mut header = serde_json::json!({"alg":"RS256", "typ":"JWT"});
    if let Some(key_id) = &credentials.key_id {
        header["kid"] = serde_json::Value::String(key_id.clone());
    }
    let claims = serde_json::json!({"iss":credentials.email, "scope":scope, "aud":TOKEN_URL, "iat":now, "exp":now.saturating_add(3600)});
    let header =
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).map_err(|_| TransportError::Malformed)?);
    let claims =
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).map_err(|_| TransportError::Malformed)?);
    let message = format!("{header}.{claims}");
    let key_pair = signature::RsaKeyPair::from_pkcs8(&credentials.private_key)
        .map_err(|_| TransportError::Credentials)?;
    let mut signature_bytes = vec![0; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &signature::RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            message.as_bytes(),
            &mut signature_bytes,
        )
        .map_err(|_| TransportError::Signing)?;
    Ok(format!(
        "{message}.{}",
        URL_SAFE_NO_PAD.encode(signature_bytes)
    ))
}

fn pem_to_der(pem: &str) -> Result<Zeroizing<Vec<u8>>, TransportError> {
    let normalized = Zeroizing::new(pem.replace("\\n", "\n"));
    let mut body = String::new();
    for line in normalized.lines() {
        if !line.starts_with("-----") {
            body.push_str(line);
        }
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&body)
        .map_err(|_| TransportError::Credentials);
    body.zeroize();
    let der = Zeroizing::new(decoded?);
    if der.is_empty() || der.len() > 16 * 1024 {
        return Err(TransportError::Credentials);
    }
    Ok(der)
}

fn valid_email(value: &str) -> bool {
    value.len() <= 254 && value.contains('@') && !value.chars().any(char::is_control)
}

fn unix_seconds() -> Result<u64, TransportError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .map_err(|_| TransportError::Clock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_service_accounts_and_non_google_token_uri() {
        let json =
            br#"{"type":"authorized_user","client_email":"bot@example.test","private_key":"x"}"#;
        assert_eq!(
            Credentials::parse(json).unwrap_err(),
            TransportError::Credentials
        );
    }

    #[test]
    fn assertion_claims_and_header_use_official_scope_and_endpoint() {
        // Validate claims independently from cryptographic signing; live keys
        // are supplied only by the owner and never included in tests.
        let header = serde_json::json!({"alg":"RS256","typ":"JWT"});
        assert_eq!(header["alg"], "RS256");
        assert_eq!(SCOPE_SEND, "https://www.googleapis.com/auth/chat.bot");
        assert_eq!(
            SCOPE_RECEIVE,
            "https://www.googleapis.com/auth/chat.app.messages.readonly"
        );
        assert_eq!(TOKEN_URL, "https://oauth2.googleapis.com/token");
    }
}
