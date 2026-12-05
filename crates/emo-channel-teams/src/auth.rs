use std::time::Duration;

use emo_core::{EmoError, EmoResult};
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::config::{BOT_FRAMEWORK_SCOPE, TeamsConfig};
use crate::gateway::ConnectError;

pub(crate) const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub(crate) struct AccessToken(Zeroizing<String>);

impl AccessToken {
    pub(crate) fn new(value: String) -> Option<Self> {
        let value = Zeroizing::new(value);
        (!value.is_empty()
            && value.len() <= 32 * 1024
            && value.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
            }))
        .then_some(Self(value))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccessToken(<redacted>)")
    }
}

pub(crate) fn http_client() -> EmoResult<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .https_only(true)
        .timeout(HTTP_TIMEOUT)
        .user_agent("emo-teams/0.1")
        .build()
        .map_err(|_| EmoError::Channel("Teams HTTP client initialization failed".into()))
}

pub(crate) async fn bounded_response(
    mut response: reqwest::Response,
) -> Result<Zeroizing<Vec<u8>>, ConnectError> {
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ConnectError::Transport)?
    {
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err(ConnectError::Protocol);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

struct CachedToken {
    token: AccessToken,
    refresh_at: Instant,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

fn parse_token(bytes: &[u8], now: Instant) -> Result<CachedToken, ConnectError> {
    let response: TokenResponse =
        serde_json::from_slice(bytes).map_err(|_| ConnectError::Protocol)?;
    let token = AccessToken::new(response.access_token).ok_or(ConnectError::Protocol)?;
    let lifetime = response.expires_in;
    if !(1..=86_400).contains(&lifetime) {
        return Err(ConnectError::Protocol);
    }
    Ok(CachedToken {
        token,
        refresh_at: now + Duration::from_secs(lifetime.saturating_sub(60)),
    })
}

pub(crate) struct EntraTokenClient {
    config: TeamsConfig,
    client: Client,
    cache: Mutex<Option<CachedToken>>,
}

impl EntraTokenClient {
    pub(crate) fn new(config: TeamsConfig, client: Client) -> Self {
        Self {
            config,
            client,
            cache: Mutex::new(None),
        }
    }

    pub(crate) async fn acquire(&self) -> Result<AccessToken, ConnectError> {
        let mut cache = self.cache.lock().await;
        let now = Instant::now();
        if let Some(entry) = cache.as_ref().filter(|entry| now < entry.refresh_at) {
            return Ok(entry.token.clone());
        }
        let form = Zeroizing::new({
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", "client_credentials")
                .append_pair("client_id", self.config.client_id())
                .append_pair("client_secret", self.config.client_secret())
                .append_pair("scope", BOT_FRAMEWORK_SCOPE);
            form.finish()
        });
        let response = self
            .client
            .post(self.config.token_endpoint())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form.to_string())
            .send()
            .await
            .map_err(|_| ConnectError::Transport)?;
        ConnectError::check_response(&response, true)?;
        let entry = parse_token(&bounded_response(response).await?, now)?;
        let token = entry.token.clone();
        *cache = Some(entry);
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_response_validation_and_debug_are_content_free() {
        let now = Instant::now();
        let entry = parse_token(
            br#"{"access_token":"synthetic-token","expires_in":120}"#,
            now,
        )
        .unwrap();
        assert_eq!(entry.refresh_at, now + Duration::from_secs(60));
        assert!(!format!("{:?}", entry.token).contains("synthetic-token"));
        assert!(parse_token(br#"{"access_token":"bearer token","expires_in":120}"#, now).is_err());
        assert!(parse_token(br#"{"access_token":"synthetic-token","expires_in":0}"#, now).is_err());
    }
}
