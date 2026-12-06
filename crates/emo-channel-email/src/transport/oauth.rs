//! OAuth2 refresh boundary. Implementations receive only the refresh credential
//! in memory; returned access tokens are redacted and zeroized on drop.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use emo_core::{EmoError, EmoResult, SecretBytes, decode_secret_json_string};
use reqwest::Client;
use serde::Deserialize;
use serde_json::value::RawValue;
use zeroize::Zeroizing;

pub const ENV_OAUTH_TOKEN_URL: &str = "EMO_EMAIL_OAUTH_TOKEN_URL";
pub const ENV_OAUTH_CLIENT_ID: &str = "EMO_EMAIL_OAUTH_CLIENT_ID";
pub const ENV_OAUTH_CLIENT_SECRET: &str = "EMO_EMAIL_OAUTH_CLIENT_SECRET";
pub const ENV_OAUTH_SCOPE: &str = "EMO_EMAIL_OAUTH_SCOPE";
pub const ENV_IMAP_USERNAME: &str = "EMO_EMAIL_IMAP_USERNAME";
pub const ENV_SMTP_USERNAME: &str = "EMO_EMAIL_SMTP_USERNAME";

const MAX_TOKEN_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// Refresh boundary for an OAuth2 access token. The supplied secret is the
/// account's refresh token when refresh is configured, or its existing access
/// token for a static provider.
#[async_trait]
pub trait OAuthTokenProvider: Send + Sync {
    async fn access_token(&self, credential: &SecretBytes) -> EmoResult<SecretBytes>;
}

/// Useful for short-lived/manual tokens and deterministic tests.
#[derive(Clone, Default)]
pub struct StaticOAuthTokenProvider;

#[async_trait]
impl OAuthTokenProvider for StaticOAuthTokenProvider {
    async fn access_token(&self, credential: &SecretBytes) -> EmoResult<SecretBytes> {
        validate_token(credential.as_bytes())?;
        Ok(credential.clone())
    }
}

/// HTTPS-only OAuth2 refresh-token grant provider configured by environment.
/// Redirects are disabled so credentials can never be forwarded to another
/// origin. Error responses and network errors are never included in errors.
#[derive(Clone)]
pub struct EnvOAuthTokenProvider {
    client: Client,
    endpoint: Option<reqwest::Url>,
    client_id: Option<Zeroizing<String>>,
    client_secret: Option<Zeroizing<String>>,
    scope: Option<String>,
    invalid: bool,
}

impl EnvOAuthTokenProvider {
    pub fn from_env() -> EmoResult<Self> {
        let endpoint = match std::env::var(ENV_OAUTH_TOKEN_URL) {
            Ok(value) if !value.trim().is_empty() => Some(parse_endpoint(&value)?),
            Ok(_) => None,
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(EmoError::InvalidInput(
                    "email OAuth token URL is invalid".into(),
                ));
            }
        };
        let client_id = optional_secret_env(ENV_OAUTH_CLIENT_ID)?;
        let client_secret = optional_secret_env(ENV_OAUTH_CLIENT_SECRET)?;
        if endpoint.is_some() && client_id.is_none() {
            return Err(EmoError::InvalidInput(
                "email OAuth refresh requires a client id".into(),
            ));
        }
        if endpoint.is_none() && (client_id.is_some() || client_secret.is_some()) {
            return Err(EmoError::InvalidInput(
                "email OAuth client settings require a token URL".into(),
            ));
        }
        let scope = match std::env::var(ENV_OAUTH_SCOPE) {
            Ok(value) if !value.trim().is_empty() => Some(value),
            Ok(_) => None,
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(EmoError::InvalidInput(
                    "email OAuth scope is invalid".into(),
                ));
            }
        };
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| EmoError::Channel("email OAuth client initialization failed".into()))?;
        Ok(Self {
            client,
            endpoint,
            client_id,
            client_secret,
            scope,
            invalid: false,
        })
    }

    /// Test/integration seam; the endpoint must still be HTTPS.
    pub fn new(
        endpoint: reqwest::Url,
        client_id: String,
        client_secret: Option<String>,
        scope: Option<String>,
    ) -> EmoResult<Self> {
        let client_id = Zeroizing::new(client_id);
        let client_secret = client_secret.map(Zeroizing::new);
        if client_id.trim().is_empty()
            || client_secret
                .as_deref()
                .is_some_and(|secret| secret.trim().is_empty())
        {
            return Err(EmoError::InvalidInput(
                "email OAuth client configuration is invalid".into(),
            ));
        }
        if endpoint.scheme() != "https"
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(EmoError::InvalidInput(
                "email OAuth token URL must be HTTPS without credentials, query, or fragment"
                    .into(),
            ));
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| EmoError::Channel("email OAuth client initialization failed".into()))?;
        Ok(Self {
            client,
            endpoint: Some(endpoint),
            client_id: Some(client_id),
            client_secret,
            scope,
            invalid: false,
        })
    }
}

pub(super) fn unavailable() -> EnvOAuthTokenProvider {
    EnvOAuthTokenProvider {
        client: Client::new(),
        endpoint: None,
        client_id: None,
        client_secret: None,
        scope: None,
        invalid: true,
    }
}

impl std::fmt::Debug for EnvOAuthTokenProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvOAuthTokenProvider")
            .field("refresh_enabled", &self.endpoint.is_some())
            .field("client_id", &"<redacted>")
            .field("client_secret", &"<redacted>")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl OAuthTokenProvider for EnvOAuthTokenProvider {
    async fn access_token(&self, credential: &SecretBytes) -> EmoResult<SecretBytes> {
        if self.invalid {
            return Err(EmoError::Channel(
                "email OAuth configuration is invalid".into(),
            ));
        }
        let refresh_token = std::str::from_utf8(credential.as_bytes())
            .map_err(|_| EmoError::Channel("email OAuth credential is invalid".into()))?;
        validate_token(refresh_token.as_bytes())?;
        let Some(endpoint) = self.endpoint.as_ref() else {
            return Ok(credential.clone());
        };
        let client_id = self
            .client_id
            .as_ref()
            .ok_or_else(|| EmoError::Channel("email OAuth refresh is not configured".into()))?;
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id.as_str()),
        ];
        if let Some(secret) = self.client_secret.as_ref() {
            form.push(("client_secret", secret.as_str()));
        }
        if let Some(scope) = self.scope.as_ref() {
            form.push(("scope", scope.as_str()));
        }
        let mut response = self
            .client
            .post(endpoint.clone())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encode_refresh_form(&form)?)
            .send()
            .await
            .map_err(|_| EmoError::Channel("email OAuth refresh request failed".into()))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(EmoError::Channel("email OAuth refresh was rejected".into()));
        }
        // Reserve the maximum up front; growth must not retire an unwiped
        // allocation containing response bytes.
        let mut body = Zeroizing::new(Vec::with_capacity(MAX_RESPONSE_BYTES));
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| EmoError::Channel("email OAuth refresh response failed".into()))?
        {
            if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(EmoError::Channel(
                    "email OAuth refresh response exceeds limit".into(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let parsed: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| EmoError::Channel("email OAuth refresh response is invalid".into()))?;
        if !parsed.validate_type() {
            return Err(EmoError::Channel(
                "email OAuth token type is unsupported".into(),
            ));
        }
        let token = decode_secret_json_string(parsed.access_token.get())
            .ok_or_else(|| EmoError::Channel("email OAuth refresh response is invalid".into()))?;
        validate_token(token.as_bytes())?;
        Ok(SecretBytes::from_zeroizing_text(token))
    }
}

fn encode_refresh_form(fields: &[(&str, &str)]) -> EmoResult<Bytes> {
    fn encode(text: &str) -> form_urlencoded::ByteSerialize<'_> {
        form_urlencoded::byte_serialize(text.as_bytes())
    }
    let capacity: usize = fields
        .iter()
        .map(|(key, value)| {
            encode(key)
                .chain(encode(value))
                .map(str::len)
                .sum::<usize>()
                + 2
        })
        .sum();
    if capacity > MAX_RESPONSE_BYTES {
        return Err(EmoError::InvalidInput(
            "email OAuth refresh form exceeds limit".into(),
        ));
    }
    let mut encoded = Zeroizing::new(Vec::with_capacity(capacity));
    for (key, value) in fields {
        if !encoded.is_empty() {
            encoded.push(b'&');
        }
        for part in encode(key) {
            encoded.extend_from_slice(part.as_bytes());
        }
        encoded.push(b'=');
        for part in encode(value) {
            encoded.extend_from_slice(part.as_bytes());
        }
    }
    // HTTP body and retry clones share the wiping owner, rather than turning
    // a serialized form String into ordinary Bytes storage.
    Ok(Bytes::from_owner(encoded))
}

#[derive(Deserialize)]
struct TokenResponse<'a> {
    #[serde(borrow)]
    access_token: &'a RawValue,
    #[serde(default, borrow)]
    token_type: Option<&'a RawValue>,
}

impl TokenResponse<'_> {
    fn validate_type(&self) -> bool {
        self.token_type.as_ref().is_none_or(|kind| {
            decode_secret_json_string(kind.get())
                .is_some_and(|kind| kind.eq_ignore_ascii_case("Bearer"))
        })
    }
}

fn validate_token(token: &[u8]) -> EmoResult<()> {
    if token.is_empty()
        || token.len() > MAX_TOKEN_BYTES
        || token.iter().any(|byte| *byte <= 0x20 || *byte == 0x7f)
    {
        return Err(EmoError::Channel("email OAuth token is invalid".into()));
    }
    Ok(())
}

/// Validate the username syntax accepted by the IMAP connector.
pub fn validate_imap_username(username: &str) -> EmoResult<()> {
    if valid_username_shape(username, false) {
        Ok(())
    } else {
        Err(EmoError::InvalidInput(
            "email IMAP username is invalid".into(),
        ))
    }
}

/// Validate the username syntax accepted by the SMTP connector.
pub fn validate_smtp_username(username: &str) -> EmoResult<()> {
    if valid_username_shape(username, true) {
        Ok(())
    } else {
        Err(EmoError::InvalidInput(
            "email SMTP username is invalid".into(),
        ))
    }
}

fn valid_username_shape(username: &str, reject_comma: bool) -> bool {
    !username.trim().is_empty()
        && username.len() <= 1024
        && !username
            .chars()
            .any(|character| character.is_control() || (reject_comma && character == ','))
}

/// Validate an OAuth refresh endpoint without creating a client or performing I/O.
pub fn validate_oauth_token_url(value: &str) -> EmoResult<()> {
    parse_endpoint(value).map(|_| ())
}

fn parse_endpoint(value: &str) -> EmoResult<reqwest::Url> {
    let endpoint = reqwest::Url::parse(value)
        .map_err(|_| EmoError::InvalidInput("email OAuth token URL is invalid".into()))?;
    if endpoint.scheme() != "https"
        || endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(EmoError::InvalidInput(
            "email OAuth token URL must be HTTPS without credentials, query, or fragment".into(),
        ));
    }
    Ok(endpoint)
}

pub(super) fn optional_secret_env(name: &str) -> EmoResult<Option<Zeroizing<String>>> {
    match std::env::var(name) {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) if value.trim().is_empty() => {
            drop(Zeroizing::new(value));
            Err(EmoError::InvalidInput(
                "email credential environment configuration is invalid".into(),
            ))
        }
        Ok(value) => Ok(Some(Zeroizing::new(value))),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(value)) => {
            drop(Zeroizing::new(value.into_encoded_bytes()));
            Err(EmoError::InvalidInput(
                "email credential environment configuration is invalid".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_form_escapes_fields_and_keeps_shared_body_alive() {
        let form =
            encode_refresh_form(&[("grant_type", "refresh_token"), ("client_secret", "a+b &é")])
                .unwrap();
        let owned_by_http = form.clone();
        drop(form);
        assert!(
            owned_by_http.as_ref() == b"grant_type=refresh_token&client_secret=a%2Bb+%26%C3%A9"
        );
    }
}
