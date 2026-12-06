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
        for profile in profiles {
            profile.validate()?;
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

    pub fn register_profile(&mut self, profile: ConnectionProfile) -> EmoResult<()> {
        profile.validate()?;
        if self.profiles.contains_key(&profile.connection_id) {
            return Err(EmoError::InvalidInput(
                "duplicate webhook connection_id".into(),
            ));
        }
        self.profiles.insert(profile.connection_id.clone(), profile);
        Ok(())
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

    pub(crate) fn adapters(&self) -> impl Iterator<Item = (&String, &Arc<dyn WebhookAdapter>)> {
        self.adapters.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    pub fn diagnostics(&self) -> Vec<ConnectionDiagnostic> {
        self.diagnostics_with_runtime(true)
    }

    pub fn diagnostics_with_runtime(&self, runtime_available: bool) -> Vec<ConnectionDiagnostic> {
        self.profiles
            .values()
            .map(|profile| {
                self.diagnostic_with_runtime(&profile.connection_id, runtime_available)
                    .expect("profile exists")
            })
            .collect()
    }

    pub fn diagnostic(&self, connection_id: &str) -> Option<ConnectionDiagnostic> {
        self.diagnostic_with_runtime(connection_id, true)
    }

    pub fn diagnostic_with_runtime(
        &self,
        connection_id: &str,
        runtime_available: bool,
    ) -> Option<ConnectionDiagnostic> {
        let profile = self.profiles.get(connection_id)?;
        let adapter = self.adapters.get(connection_id);
        let implemented = adapter
            .map(|adapter| adapter.implemented_capabilities())
            .unwrap_or_default();
        Some(ConnectionDiagnostic::new(
            profile.clone(),
            runtime_available && adapter.is_some(),
            &implemented,
            Some("unix_webhook"),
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

    #[test]
    fn listener_unavailability_degrades_ready_diagnostics() {
        const SECRET_ENV: &str = "EMO_WEBHOOK_REGISTRY_TEST_SIGNING_SECRET";
        unsafe { std::env::set_var(SECRET_ENV, "synthetic") };
        let mut profile = ConnectionProfile::new("a", "douyin", "enterprise", "mini_app");
        profile.enabled = true;
        profile.ingress.configured = true;
        profile.capabilities.verified = true;
        profile.capabilities.inbound_event = true;
        profile.signing_secret_env = Some(SECRET_ENV.into());
        let mut registry = WebhookRegistry::from_profiles(vec![profile]).unwrap();
        registry.register_adapter("a", Arc::new(NoAdapter)).unwrap();

        let ready = registry.diagnostic("a").unwrap();
        assert_eq!(ready.status, crate::model::ConnectionStatus::Ready);
        assert!(ready.adapter_available);
        assert_eq!(
            ready.effective_capabilities,
            vec![crate::model::WebhookCapability::InboundEvent]
        );

        let unavailable = registry.diagnostic_with_runtime("a", false).unwrap();
        assert_eq!(unavailable.status, crate::model::ConnectionStatus::Degraded);
        assert_eq!(
            unavailable.reason,
            crate::model::ConnectionReasonCode::AdapterUnavailable
        );
        assert!(!unavailable.adapter_available);
        assert!(unavailable.effective_capabilities.is_empty());
    }

    #[test]
    fn attachment_diagnostics_require_effective_parents() {
        let mut registry = WebhookRegistry::from_profiles(vec![
            attachment_profile("send-child-only", true, false),
            attachment_profile("receive-child-only", false, true),
        ])
        .unwrap();
        registry
            .register_adapter(
                "send-child-only",
                Arc::new(CapabilityAdapter(vec![
                    crate::model::WebhookCapability::AttachmentSend,
                ])),
            )
            .unwrap();
        registry
            .register_adapter(
                "receive-child-only",
                Arc::new(CapabilityAdapter(vec![
                    crate::model::WebhookCapability::AttachmentReceive,
                ])),
            )
            .unwrap();

        for connection_id in ["send-child-only", "receive-child-only"] {
            let diagnostic = registry.diagnostic(connection_id).unwrap();
            assert_eq!(diagnostic.status, crate::model::ConnectionStatus::Ready);
            assert!(diagnostic.effective_capabilities.is_empty());
        }
    }

    #[test]
    fn attachment_diagnostics_include_effective_parent_and_child() {
        let mut registry =
            WebhookRegistry::from_profiles(vec![attachment_profile("attachments", true, true)])
                .unwrap();
        registry
            .register_adapter(
                "attachments",
                Arc::new(CapabilityAdapter(vec![
                    crate::model::WebhookCapability::InboundEvent,
                    crate::model::WebhookCapability::SendInSession,
                    crate::model::WebhookCapability::AttachmentReceive,
                    crate::model::WebhookCapability::AttachmentSend,
                ])),
            )
            .unwrap();

        let diagnostic = registry.diagnostic("attachments").unwrap();
        assert_eq!(diagnostic.status, crate::model::ConnectionStatus::Ready);
        assert_eq!(
            diagnostic.effective_capabilities,
            vec![
                crate::model::WebhookCapability::InboundEvent,
                crate::model::WebhookCapability::SendInSession,
                crate::model::WebhookCapability::AttachmentReceive,
                crate::model::WebhookCapability::AttachmentSend,
            ]
        );
    }

    fn attachment_profile(connection_id: &str, send: bool, receive: bool) -> ConnectionProfile {
        const SECRET_ENV: &str = "EMO_WEBHOOK_REGISTRY_ATTACHMENT_TEST_SIGNING_SECRET";
        unsafe { std::env::set_var(SECRET_ENV, "synthetic") };
        let mut profile = ConnectionProfile::new(connection_id, "douyin", "enterprise", "mini_app");
        profile.enabled = true;
        profile.ingress.configured = true;
        profile.capabilities.verified = true;
        profile.signing_secret_env = Some(SECRET_ENV.into());
        if send {
            profile.capabilities.send_in_session = true;
            profile.capabilities.attachment_send = true;
        }
        if receive {
            profile.capabilities.inbound_event = true;
            profile.capabilities.attachment_receive = true;
        }
        profile
    }

    struct CapabilityAdapter(Vec<crate::model::WebhookCapability>);

    #[async_trait::async_trait]
    impl WebhookAdapter for CapabilityAdapter {
        fn implemented_capabilities(&self) -> Vec<crate::model::WebhookCapability> {
            self.0.clone()
        }

        async fn verify(
            &self,
            _request: &crate::model::RawWebhookRequest,
            _profile: &ConnectionProfile,
        ) -> Result<crate::model::VerifiedRequest, crate::model::WebhookReject> {
            unreachable!()
        }
    }

    struct NoAdapter;

    #[async_trait::async_trait]
    impl WebhookAdapter for NoAdapter {
        fn implemented_capabilities(&self) -> Vec<crate::model::WebhookCapability> {
            vec![crate::model::WebhookCapability::InboundEvent]
        }

        async fn verify(
            &self,
            _request: &crate::model::RawWebhookRequest,
            _profile: &ConnectionProfile,
        ) -> Result<crate::model::VerifiedRequest, crate::model::WebhookReject> {
            unreachable!()
        }
    }
}
