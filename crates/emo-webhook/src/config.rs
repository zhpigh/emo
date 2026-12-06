use std::time::Duration;

use emo_core::{EmoError, EmoResult, SecretBytes};

use crate::registry::WebhookRegistry;

pub const ENV_GATEWAY_TOKEN: &str = "EMO_WEBHOOK_GATEWAY_TOKEN";
pub const ENV_QUEUE_CAPACITY: &str = "EMO_WEBHOOK_QUEUE_CAPACITY";
pub const ENV_MAX_BODY_BYTES: &str = "EMO_WEBHOOK_MAX_BODY_BYTES";
pub const ENV_DEDUP_CAPACITY: &str = "EMO_WEBHOOK_DEDUP_CAPACITY";
pub const ENV_DEDUP_TTL_SECONDS: &str = "EMO_WEBHOOK_DEDUP_TTL_SECONDS";
pub const ENV_VERIFY_TIMEOUT_SECONDS: &str = "EMO_WEBHOOK_VERIFY_TIMEOUT_SECONDS";
pub const ENV_ACCEPT_TIMEOUT_SECONDS: &str = "EMO_WEBHOOK_ACCEPT_TIMEOUT_SECONDS";

#[derive(Debug, Clone)]
pub struct WebhookListenerConfig {
    /// The transport is a Unix domain socket inside the daemon's private run
    /// directory. There is no TCP host or port option.
    pub gateway_token: SecretBytes,
    pub queue_capacity: usize,
    pub max_body_bytes: usize,
    pub dedup_capacity: usize,
    pub dedup_ttl: Duration,
    pub max_concurrent_connections: usize,
    pub verify_timeout: Duration,
    pub accept_timeout: Duration,
}

impl Default for WebhookListenerConfig {
    fn default() -> Self {
        Self {
            gateway_token: SecretBytes::from_text(""),
            queue_capacity: 1_024,
            max_body_bytes: 1024 * 1024,
            dedup_capacity: 4_096,
            dedup_ttl: Duration::from_secs(10 * 60),
            max_concurrent_connections: 64,
            verify_timeout: Duration::from_secs(5),
            accept_timeout: Duration::from_secs(5),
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
        let mut config = Self {
            registry: WebhookRegistry::from_env()?,
            listener: None,
        };
        config.ensure_listener()?;
        Ok(config)
    }

    /// Reconcile the optional listener after adapters have registered their
    /// profiles. This is required for adapters such as Instagram whose profile
    /// is derived from channel configuration rather than the generic registry
    /// environment document.
    pub fn ensure_listener(&mut self) -> EmoResult<()> {
        if self.listener.is_some() {
            return Ok(());
        }
        let token = match std::env::var(ENV_GATEWAY_TOKEN) {
            Ok(token) => token,
            Err(std::env::VarError::NotPresent) if self.registry.is_empty() => return Ok(()),
            Err(std::env::VarError::NotPresent) => {
                return Err(EmoError::InvalidInput(format!(
                    "{ENV_GATEWAY_TOKEN} is required for webhook ingress"
                )));
            }
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(EmoError::InvalidInput(format!(
                    "{ENV_GATEWAY_TOKEN} must be valid UTF-8"
                )));
            }
        };
        if token.is_empty() {
            return Err(EmoError::InvalidInput(
                "webhook gateway token must not be empty".into(),
            ));
        }
        let mut listener = WebhookListenerConfig {
            gateway_token: SecretBytes::from_text(token),
            ..WebhookListenerConfig::default()
        };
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
        listener.verify_timeout = Duration::from_secs(env_number(
            ENV_VERIFY_TIMEOUT_SECONDS,
            listener.verify_timeout.as_secs(),
            1,
            60,
        )?);
        listener.accept_timeout = Duration::from_secs(env_number(
            ENV_ACCEPT_TIMEOUT_SECONDS,
            listener.accept_timeout.as_secs(),
            1,
            60,
        )?);
        self.listener = Some(listener);
        Ok(())
    }
}

fn env_number<T: std::str::FromStr + TryFrom<u64>>(
    name: &str,
    default: T,
    min: u64,
    max: u64,
) -> EmoResult<T> {
    let raw = match std::env::var(name) {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Ok(default),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(EmoError::InvalidInput(format!(
                "{name} must be valid UTF-8"
            )));
        }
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
