use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::auth::{EntraTokenClient, bounded_response};
use crate::endpoint::validate_service_url;
use crate::gateway::ConnectError;
use crate::protocol::reference;

const MAX_SEND_BYTES: usize = 28_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    service_url: Url,
    conversation_id: String,
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}|conversation:{}",
            self.service_url.as_str().trim_end_matches('/'),
            self.conversation_id
        )
    }
}

impl Destination {
    fn activity_url(&self, reply_to: Option<&str>) -> EmoResult<Url> {
        if reply_to.is_some_and(|id| !reference(id, 512)) {
            return Err(EmoError::InvalidInput(
                "Teams reply reference is invalid".into(),
            ));
        }
        let mut endpoint = self.service_url.clone();
        let mut segments = endpoint
            .path_segments_mut()
            .map_err(|_| EmoError::InvalidInput("Teams activity URL is invalid".into()))?;
        segments.pop_if_empty().extend([
            "v3",
            "conversations",
            &self.conversation_id,
            "activities",
        ]);
        if let Some(reply) = reply_to {
            segments.push(reply);
        }
        drop(segments);
        Ok(endpoint)
    }
}

/// Explicit targets require an official connector URL and a conversation ID.
pub fn parse_destination(value: &str) -> EmoResult<Destination> {
    let error = || {
        EmoError::InvalidInput(
            "Teams destination must be <official-service-url>|conversation:<id>".into(),
        )
    };
    if value.len() > 2048 + "|conversation:".len() + 512 {
        return Err(error());
    }
    let (service_url, conversation_id) = value.split_once("|conversation:").ok_or_else(error)?;
    if !reference(conversation_id, 512) {
        return Err(error());
    }
    Ok(Destination {
        service_url: validate_service_url(service_url)?,
        conversation_id: conversation_id.to_owned(),
    })
}

#[async_trait]
pub trait TeamsTransport: Send + Sync {
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        reply_to: Option<&str>,
    ) -> EmoResult<String>;
}

pub(crate) struct HttpTransport {
    tokens: Arc<EntraTokenClient>,
    client: reqwest::Client,
}

impl HttpTransport {
    pub(crate) fn new(tokens: Arc<EntraTokenClient>, client: reqwest::Client) -> Self {
        Self { tokens, client }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TextActivity<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    text_format: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct ActivityResponse {
    id: String,
}

#[async_trait]
impl TeamsTransport for HttpTransport {
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        reply_to: Option<&str>,
    ) -> EmoResult<String> {
        if text.is_empty() || text.len() > MAX_SEND_BYTES {
            return Err(EmoError::InvalidInput(
                "Teams text must be between 1 and 28000 bytes".into(),
            ));
        }
        let endpoint = destination.activity_url(reply_to)?;
        let token = self.tokens.acquire().await?;
        let activity = TextActivity {
            kind: "message",
            text,
            text_format: "plain",
            reply_to_id: reply_to,
        };
        let response = self
            .client
            .post(endpoint)
            .bearer_auth(token.expose())
            .json(&activity)
            .send()
            .await
            .map_err(|_| EmoError::Channel("Teams send failed; delivery may be unknown".into()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(EmoError::Channel(format!(
                "Teams send returned HTTP {}",
                status.as_u16()
            )));
        }
        let body: ActivityResponse = serde_json::from_slice(&bounded_response(response).await?)
            .map_err(|_| ConnectError::Protocol)?;
        if !reference(&body.id, 512) {
            return Err(ConnectError::Protocol.into());
        }
        Ok(body.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_and_reply_keep_connector_prefix_and_use_safe_segments() {
        let destination = parse_destination("https://smba.trafficmanager.net/amer/region-id/|conversation:19:team@thread.tacv2;messageid=123").unwrap();
        let endpoint = destination.activity_url(Some("message-123")).unwrap();
        assert_eq!(
            endpoint.as_str(),
            "https://smba.trafficmanager.net/amer/region-id/v3/conversations/19:team@thread.tacv2;messageid=123/activities/message-123"
        );
        assert!(
            destination
                .activity_url(None)
                .unwrap()
                .path()
                .ends_with("/activities")
        );
        assert!(destination.activity_url(Some("%2fexample")).is_err());
        for bad in [
            "conversation:id",
            "https://evil.example/amer/|conversation:id",
            "https://smba.trafficmanager.net/amer/|conversation:%2f",
            "https://smba.trafficmanager.net/amer/|conversation:..",
            "https://smba.trafficmanager.net/amer/|conversation:x|y",
        ] {
            assert!(parse_destination(bad).is_err());
        }
    }
}
