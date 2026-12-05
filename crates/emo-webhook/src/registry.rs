use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

use emo_core::{EmoError, EmoResult, SecretBytes};

use crate::model::{ConnectionDiagnostic, ConnectionProfile, WebhookAdapter};

pub const ENV_CONNECTIONS_JSON: &str = "EMO_WEBHOOK_CONNECTIONS_JSON";

#[derive(Clone, Default)]
pub struct WebhookRegistry {
    profiles: BTreeMap<String, ConnectionProfile>,
    adapters: HashMap<String, Arc<dyn WebhookAdapter>>,
}

impl fmt::Debug for WebhookRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookRegistry")
            .field("connection_ids", &self.profiles.keys().collect::<Vec<_>>())
            .field("adapter_count", &self.adapters.len())
            .finish()
    }
}

impl WebhookRegistry {
    pub fn from_profiles(profiles: Vec<ConnectionProfile>) -> EmoResult<Self> {
        let mut normalized = BTreeMap::new();
        for mut profile in profiles {
            profile.validate_and_normalize()?;
            if normalized
                .insert(profile.connection_id.clone(), profile)
                .is_some()
            {
                return Err(EmoError::InvalidInput(
                    "duplicate webhook connection_id".into(),
                ));
            }
        }
        Ok(Self {
            profiles: normalized,
            adapters: HashMap::new(),
        })
    }

    /// Read connection metadata from the environment. This performs no network
    /// I/O and never copies a secret value into the registry.
    pub fn from_env() -> EmoResult<Self> {
        match std::env::var(ENV_CONNECTIONS_JSON) {
            Ok(value) => {
                let profiles: Vec<ConnectionProfile> =
                    serde_json::from_str(&value).map_err(|_| {
                        EmoError::InvalidInput("webhook connection config is invalid".into())
                    })?;
                Self::from_profiles(profiles)
            }
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(std::env::VarError::NotUnicode(_)) => Err(EmoError::InvalidInput(
                "webhook connection config must be UTF-8".into(),
            )),
        }
    }

    pub fn register_adapter(
        &mut self,
        connection_id: &str,
        adapter: Arc<dyn WebhookAdapter>,
    ) -> EmoResult<()> {
        if !self.profiles.contains_key(connection_id) {
            return Err(EmoError::NotFound);
        }
        self.adapters.insert(connection_id.to_owned(), adapter);
        Ok(())
    }

    pub fn get(&self, connection_id: &str) -> Option<&ConnectionProfile> {
        self.profiles.get(connection_id)
    }

    pub fn adapter(&self, connection_id: &str) -> Option<Arc<dyn WebhookAdapter>> {
        self.adapters.get(connection_id).cloned()
    }

    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    pub fn diagnostics(&self) -> Vec<ConnectionDiagnostic> {
        self.profiles
            .values()
            .map(|profile| {
                self.diagnostic(&profile.connection_id)
                    .expect("profile exists")
            })
            .collect()
    }

    pub fn diagnostic(&self, connection_id: &str) -> Option<ConnectionDiagnostic> {
        let profile = self.profiles.get(connection_id)?;
        Some(ConnectionDiagnostic::new(
            profile.clone(),
            self.adapters.contains_key(connection_id),
            Some("loopback_webhook"),
        ))
    }

    /// Validate the gateway token in constant time. The token stays in
    /// `SecretBytes`; the HTTP layer never logs or serializes it.
    pub fn authorize_gateway(&self, supplied: &[u8], expected: &SecretBytes) -> bool {
        use subtle::ConstantTimeEq;
        !expected.is_empty() && supplied.ct_eq(expected.as_bytes()).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_sorted_and_rejects_duplicate_ids() {
        let mut registry = WebhookRegistry::from_profiles(vec![
            ConnectionProfile::new("b", "kuaishou", "enterprise", "developer_app"),
            ConnectionProfile::new("a", "douyin", "enterprise", "mini_app"),
        ])
        .unwrap();
        assert_eq!(registry.diagnostics()[0].profile.connection_id, "a");
        assert!(registry.diagnostic("missing").is_none());
        assert!(
            registry
                .register_adapter("missing", Arc::new(NoAdapter))
                .is_err()
        );

        assert!(
            WebhookRegistry::from_profiles(vec![
                ConnectionProfile::new("a", "douyin", "enterprise", "mini_app"),
                ConnectionProfile::new("a", "kuaishou", "enterprise", "developer_app"),
            ])
            .is_err()
        );
    }

    struct NoAdapter;

    #[async_trait::async_trait]
    impl WebhookAdapter for NoAdapter {
        async fn verify(
            &self,
            _request: &crate::model::RawWebhookRequest,
            _profile: &ConnectionProfile,
        ) -> Result<crate::model::VerifiedRequest, crate::model::WebhookReject> {
            unreachable!()
        }
    }
}
