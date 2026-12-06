//! Fail-closed Xiaohongshu mini-program customer-service crate.
//!
//! The registered adapter implements only the officially documented GET
//! challenge. The Token is read from the daemon environment at verification time
//! and never stored in diagnostics. `customer_service` contains a separate
//! memory-only send-plan contract, not a callback parser, callback
//! authentication/decryption, or sending transport. Encrypted POST callbacks,
//! actual sending, media, and production public ingress remain unavailable until
//! their official specifications and owner approvals are present.

mod challenge;
pub mod customer_service;

use std::sync::Arc;

use async_trait::async_trait;
use challenge::Challenge;
use emo_core::EmoResult;
use emo_webhook::{
    ConnectionProfile, RawWebhookRequest, VerifiedRequest, WebhookAdapter, WebhookCapability,
    WebhookReject,
};
use zeroize::Zeroizing;

/// The profile field used by other adapters is named `signing_secret_env`; for
/// Xiaohongshu it names the environment variable containing the mini-program
/// customer-service `Token`, not an HMAC key.
pub const TOKEN_ENV: &str = "XIAOHONGSHU_WEBHOOK_TOKEN";

/// Register the challenge-only adapter for every enabled Xiaohongshu profile.
/// Construction performs no environment, file, or network I/O.
pub fn register(registry: &mut emo_webhook::WebhookRegistry) -> EmoResult<()> {
    let profiles: Vec<_> = registry
        .diagnostics()
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.profile.enabled && diagnostic.profile.channel == "xiaohongshu"
        })
        .collect();
    for diagnostic in profiles {
        let profile = diagnostic.profile;
        let connection_id = profile.connection_id.clone();
        let adapter = Arc::new(XiaohongshuAdapter::new(profile));
        registry.register_adapter(&connection_id, adapter)?;
    }
    Ok(())
}

struct XiaohongshuAdapter {
    token_env: Option<String>,
}

impl XiaohongshuAdapter {
    fn new(profile: ConnectionProfile) -> Self {
        Self {
            token_env: profile.signing_secret_env,
        }
    }
}

#[async_trait]
impl WebhookAdapter for XiaohongshuAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        vec![WebhookCapability::Challenge]
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        _profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if request.method != "GET" {
            return Err(WebhookReject::BadPayload);
        }
        let env_name = self
            .token_env
            .as_deref()
            .ok_or(WebhookReject::Unavailable)?;
        let token = std::env::var(env_name).map_err(|_| WebhookReject::Unavailable)?;
        if token.is_empty() {
            return Err(WebhookReject::Unavailable);
        }
        let token = Zeroizing::new(token);
        let challenge = Challenge::parse(&request.target).map_err(|_| WebhookReject::BadPayload)?;
        if !challenge.verify(token.as_bytes()) {
            return Err(WebhookReject::Unauthorized);
        }
        Ok(VerifiedRequest::Challenge {
            response: challenge.response(),
        })
    }
}
