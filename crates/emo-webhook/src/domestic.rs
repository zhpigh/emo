//! Internal, fail-closed readiness model for Douyin, Kuaishou, and Xiaohongshu.
//!
//! This is not a platform adapter and does not establish production connectivity.

use crate::model::{ConnectionReasonCode, ConnectionStatus, WebhookCapability};

pub const DOMESTIC_CHANNELS: [&str; 3] = ["douyin", "kuaishou", "xiaohongshu"];
pub const DOMESTIC_PRODUCTION_INGRESS: ProductionIngress = ProductionIngress::Paused;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductionIngress {
    Paused,
}

impl ProductionIngress {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Paused => "paused",
        }
    }
}

/// Local authority for one proposed outbound operation. It is never inferred
/// from an inbound body and is deliberately not serializable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerAuthorization {
    Missing,
    ExplicitConfirmation,
    NarrowPolicy,
}

/// Internal state used for diagnostics and tests. The defaults are the only
/// current runtime behavior: all three channels are blocked and no provider is
/// marked verified.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomesticChannelState {
    pub provider_verified: bool,
    pub scope_granted: bool,
    pub legal_relation_verified: bool,
    pub adapter_available: bool,
    pub inbound_enabled: bool,
    pub send_enabled: bool,
    pub attachment_receive_enabled: bool,
    pub attachment_send_enabled: bool,
}

impl DomesticChannelState {
    pub fn baseline(channel: &str) -> Option<Self> {
        if DOMESTIC_CHANNELS.contains(&channel) {
            Some(Self::default())
        } else {
            None
        }
    }

    /// Production inbound is paused for every domestic channel. A local fixture
    /// may exercise parsing, but it cannot change this result.
    pub fn inbound_available(&self) -> bool {
        false
    }

    /// Sending is fail-closed until a verified provider, granted scope, legal
    /// recipient relationship, and concrete adapter exist. Owner confirmation or
    /// a narrow pre-authorized policy is an additional hard gate.
    pub fn send_available(&self, authorization: OwnerAuthorization) -> bool {
        self.provider_verified
            && self.scope_granted
            && self.legal_relation_verified
            && self.adapter_available
            && self.send_enabled
            && authorization != OwnerAuthorization::Missing
    }

    pub fn attachment_receive_available(&self) -> bool {
        self.inbound_available() && self.attachment_receive_enabled
    }

    pub fn attachment_send_available(&self, authorization: OwnerAuthorization) -> bool {
        self.send_available(authorization) && self.attachment_send_enabled
    }

    pub fn diagnostic_status(
        &self,
        authorization: OwnerAuthorization,
    ) -> (ConnectionStatus, ConnectionReasonCode) {
        if !self.provider_verified {
            return (
                ConnectionStatus::NeedsPermission,
                ConnectionReasonCode::CapabilityUnverified,
            );
        }
        if !self.scope_granted || !self.legal_relation_verified {
            return (
                ConnectionStatus::NeedsPermission,
                ConnectionReasonCode::PermissionMissing,
            );
        }
        if !self.adapter_available {
            return (
                ConnectionStatus::Degraded,
                ConnectionReasonCode::AdapterUnavailable,
            );
        }
        if !self.inbound_enabled && !self.send_enabled {
            return (
                ConnectionStatus::Degraded,
                ConnectionReasonCode::NoCapabilities,
            );
        }
        if self.inbound_enabled && !self.inbound_available() {
            return (
                ConnectionStatus::NeedsIngress,
                ConnectionReasonCode::IngressMissing,
            );
        }
        if self.send_enabled && authorization == OwnerAuthorization::Missing {
            return (
                ConnectionStatus::NeedsPermission,
                ConnectionReasonCode::PermissionMissing,
            );
        }
        if self.effective_capabilities().is_empty() {
            return (
                ConnectionStatus::Degraded,
                ConnectionReasonCode::NoCapabilities,
            );
        }
        if self.inbound_available() || self.send_available(authorization) {
            return (ConnectionStatus::Ready, ConnectionReasonCode::None);
        }
        (
            ConnectionStatus::NeedsIngress,
            ConnectionReasonCode::IngressMissing,
        )
    }

    /// This readiness model never exposes production capabilities. A real
    /// platform adapter must go through `ConnectionProfile` and the registry.
    pub fn effective_capabilities(&self) -> Vec<WebhookCapability> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_channels_start_unverified_and_blocked() {
        for channel in DOMESTIC_CHANNELS {
            let state = DomesticChannelState::baseline(channel).unwrap();
            assert!(!state.provider_verified);
            assert!(!state.scope_granted);
            assert!(!state.legal_relation_verified);
            assert!(!state.adapter_available);
            assert!(!state.inbound_enabled);
            assert!(!state.send_enabled);
            assert!(!state.attachment_receive_enabled);
            assert!(!state.attachment_send_enabled);
            assert_eq!(DOMESTIC_PRODUCTION_INGRESS, ProductionIngress::Paused);
            assert_eq!(
                state.diagnostic_status(OwnerAuthorization::Missing),
                (
                    ConnectionStatus::NeedsPermission,
                    ConnectionReasonCode::CapabilityUnverified
                )
            );
        }
    }

    #[test]
    fn baseline_does_not_claim_unknown_provider_or_channel_capabilities() {
        assert!(DomesticChannelState::baseline("not-a-channel").is_none());
        for channel in DOMESTIC_CHANNELS {
            let state = DomesticChannelState::baseline(channel).unwrap();
            assert!(!state.inbound_available());
            assert!(!state.send_available(OwnerAuthorization::Missing));
            assert!(!state.send_available(OwnerAuthorization::ExplicitConfirmation));
            assert!(!state.send_available(OwnerAuthorization::NarrowPolicy));
            assert!(state.effective_capabilities().is_empty());
        }
    }

    #[test]
    fn sends_require_verified_provider_scope_relation_adapter_and_owner_authority() {
        let mut state = DomesticChannelState::baseline("douyin").unwrap();
        state.provider_verified = true;
        state.scope_granted = true;
        state.legal_relation_verified = true;
        state.adapter_available = true;
        state.send_enabled = true;
        assert!(!state.send_available(OwnerAuthorization::Missing));
        assert!(state.send_available(OwnerAuthorization::ExplicitConfirmation));
        assert!(state.send_available(OwnerAuthorization::NarrowPolicy));
        assert_eq!(
            state.diagnostic_status(OwnerAuthorization::Missing),
            (
                ConnectionStatus::NeedsPermission,
                ConnectionReasonCode::PermissionMissing
            )
        );
        assert_eq!(
            state.diagnostic_status(OwnerAuthorization::ExplicitConfirmation),
            (
                ConnectionStatus::Degraded,
                ConnectionReasonCode::NoCapabilities
            )
        );

        state.scope_granted = false;
        assert!(!state.send_available(OwnerAuthorization::ExplicitConfirmation));
        state.scope_granted = true;
        state.provider_verified = false;
        assert!(!state.send_available(OwnerAuthorization::NarrowPolicy));
        state.provider_verified = true;
        state.legal_relation_verified = false;
        assert!(!state.send_available(OwnerAuthorization::ExplicitConfirmation));
        state.legal_relation_verified = true;
        state.adapter_available = false;
        assert!(!state.send_available(OwnerAuthorization::ExplicitConfirmation));
    }

    #[test]
    fn disabled_send_blocks_even_when_every_other_send_condition_is_granted() {
        let mut state = DomesticChannelState::baseline("douyin").unwrap();
        state.provider_verified = true;
        state.scope_granted = true;
        state.legal_relation_verified = true;
        state.adapter_available = true;
        state.send_enabled = false;
        state.attachment_send_enabled = true;

        for authorization in [
            OwnerAuthorization::ExplicitConfirmation,
            OwnerAuthorization::NarrowPolicy,
        ] {
            assert!(!state.send_available(authorization));
            assert!(!state.attachment_send_available(authorization));
        }
        assert!(state.effective_capabilities().is_empty());
    }

    #[test]
    fn attachments_require_separate_enabled_capability_and_never_default_on() {
        let mut state = DomesticChannelState::baseline("xiaohongshu").unwrap();
        state.provider_verified = true;
        state.scope_granted = true;
        state.legal_relation_verified = true;
        state.adapter_available = true;
        state.send_enabled = true;
        assert!(!state.attachment_send_available(OwnerAuthorization::ExplicitConfirmation));
        state.attachment_send_enabled = true;
        assert!(state.attachment_send_available(OwnerAuthorization::ExplicitConfirmation));
        assert!(!state.attachment_send_available(OwnerAuthorization::Missing));

        state.attachment_receive_enabled = true;
        assert!(!state.attachment_receive_available());
    }

    #[test]
    fn paused_public_ingress_cannot_become_ready_from_local_metadata() {
        let mut state = DomesticChannelState::baseline("kuaishou").unwrap();
        state.provider_verified = true;
        state.scope_granted = true;
        state.legal_relation_verified = true;
        state.adapter_available = true;
        state.inbound_enabled = true;
        assert!(!state.inbound_available());
        assert_eq!(
            state.diagnostic_status(OwnerAuthorization::Missing),
            (
                ConnectionStatus::NeedsIngress,
                ConnectionReasonCode::IngressMissing
            )
        );
        assert!(state.effective_capabilities().is_empty());
    }
}
