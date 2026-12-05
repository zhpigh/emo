use std::time::Duration;

use emo_core::{EmoError, EmoResult, SecretBytes};

use crate::registry::WebhookRegistry;

pub const ENV_GATEWAY_TOKEN: &str = "EMO_WEBHOOK_GATEWAY_TOKEN";
pub const ENV_BIND_PORT: &str = "EMO_WEBHOOK_BIND_PORT";
pub const ENV_QUEUE_CAPACITY: &str = "EMO_WEBHOOK_QUEUE_CAPACITY";
pub const ENV_MAX_BODY_BYTES: &str = "EMO_WEBHOOK_MAX_BODY_BYTES";
pub const ENV_DEDUP_CAPACITY: &str = "EMO_WEBHOOK_DEDUP_CAPACITY";
pub const ENV_DEDUP_TTL_SECONDS: &str = "EMO_WEBHOOK_DEDUP_TTL_SECONDS";

#[derive(Debug, Clone)]
pub struct WebhookListenerConfig {
    /// The host is intentionally not configurable. The server always binds
    /// `127.0.0.1`, never `0.0.0.0`.
    pub port: u16,
    pub gateway_token: SecretBytes,
    pub queue_capacity: usize,
    pub max_body_bytes: usize,
    pub dedup_capacity: usize,
    pub dedup_ttl: Duration,
    pub max_concurrent_connections: usize,
}

impl Default for WebhookListenerConfig {
    fn default() -> Self {
        Self {
            port: 18_787,
            gateway_token: SecretBytes::from_text(""),
            queue_capacity: 1_024,
            max_body_bytes: 1024 * 1024,
            dedup_capacity: 4_096,
            dedup_ttl: Duration::from_secs(10 * 60),
            max_concurrent_connections: 64,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WebhookConfig {
    pub registry: WebhookRegistry,
    pub listener: Option<WebhookListenerConfig>,
}

impl WebhookConfig {
    pub fn from_env() -> EmoResult<Self> {
        let registry = WebhookRegistry::from_env()?;
        let token = std::env::var(ENV_GATEWAY_TOKEN).ok();
        if registry.is_empty() && token.is_none() {
            return Ok(Self::default());
        }
        let token = token.ok_or_else(|| {
            EmoError::InvalidInput(format!(
                "{ENV_GATEWAY_TOKEN} is required for webhook ingress"
            ))
        })?;
        if token.is_empty() {
            return Err(EmoError::InvalidInput(
                "webhook gateway token must not be empty".into(),
            ));
        }
        let mut listener = WebhookListenerConfig {
            gateway_token: SecretBytes::from_text(token),
            ..WebhookListenerConfig::default()
        };
        listener.port = env_number(ENV_BIND_PORT, listener.port, 1, u16::MAX as u64)?;
        listener.queue_capacity =
            env_number(ENV_QUEUE_CAPACITY, listener.queue_capacity, 1, 65_536)? as usize;
        listener.max_body_bytes = env_number(
            ENV_MAX_BODY_BYTES,
            listener.max_body_bytes,
            1,
            16 * 1024 * 1024,
        )? as usize;
        listener.dedup_capacity =
            env_number(ENV_DEDUP_CAPACITY, listener.dedup_capacity, 1, 1_000_000)? as usize;
        let ttl = env_number(
            ENV_DEDUP_TTL_SECONDS,
            listener.dedup_ttl.as_secs(),
            1,
            24 * 60 * 60,
        )?;
        listener.dedup_ttl = Duration::from_secs(ttl);
        Ok(Self {
            registry,
            listener: Some(listener),
        })
    }
}

fn env_number<T: std::str::FromStr + TryFrom<u64>>(
    name: &str,
    default: T,
    min: u64,
    max: u64,
) -> EmoResult<T> {
    let Some(raw) = std::env::var(name).ok() else {
        return Ok(default);
    };
    let value = raw
        .parse::<u64>()
        .map_err(|_| EmoError::InvalidInput(format!("{name} must be an integer")))?;
    if value < min || value > max {
        return Err(EmoError::InvalidInput(format!(
            "{name} is outside its allowed range"
        )));
    }
    value
        .try_into()
        .map_err(|_| EmoError::InvalidInput(format!("{name} is outside its allowed range")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_debug_redacts_gateway_token() {
        let config = WebhookListenerConfig {
            gateway_token: SecretBytes::from_text("gateway-token-canary"),
            ..WebhookListenerConfig::default()
        };
        assert!(!format!("{config:?}").contains("gateway-token-canary"));
    }
}
