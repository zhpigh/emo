//! Fail-closed Bilibili official-platform capability state.
//!
//! Official documentation describes several permission-gated messaging-adjacent
//! surfaces: shop customer-service send/receive, an official-hosted live-room
//! danmaku event, and a restricted danmaku-send surface. This crate records those
//! distinctions without treating documentation as an entitlement or enabling a
//! channel. No transport, credentials, listener, or live API call is implemented.

/// Official Bilibili surfaces considered by the capability review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfficialSurface {
    /// Shop customer-service message sending under `SHOP_BA_CHAT`.
    ShopBaChatSend,
    /// Shop customer-service inbound event identified as `SEND_MSG`.
    ShopBaChatSendMsgReceive,
    /// Official-hosted live-room danmaku event `OPEN_LIVEROOM_DM`; program unverified.
    OfficialHostLiveroomDmReceive,
    /// Restricted live danmaku-sending surface; eligibility is not verified.
    RestrictedDanmakuSend,
    /// Main Open Platform authorization/video webhooks; not chat events.
    MainPlatformNonMessageWebhook,
    /// Separate Live Open Platform outbound WSS receive integration.
    SeparateLivePlatformWssReceive,
}

impl OfficialSurface {
    /// Documentation of a surface never means it is approved or enabled in emo.
    pub const fn enabled_for_emo(self) -> bool {
        false
    }
}

/// Stable, non-secret blockers for enabling documented Bilibili surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BilibiliBlocker {
    /// `SHOP_BA_CHAT` requires platform app review and explicit scope approval.
    ShopBaChatScopeAndAppApproval,
    /// Shop messaging also requires account/user authorization and recipient policy.
    ShopBaChatAccountConsentAndRecipientPolicy,
    /// The exact `SEND_MSG` event delivery contract/transport is not integrated.
    SendMsgReceiveContractAndIntegration,
    /// The `OPEN_LIVEROOM_DM` event entitlement and target-room scope need approval.
    OpenLiveroomDmEntitlementAndTargetScope,
    /// Danmaku send is restricted; eligibility and send-policy approval are open.
    RestrictedDanmakuSendEligibilityAndPolicy,
    /// Public webhook ingress remains paused; this affects webhook-only events.
    PublicIngressPausedForNonMessageWebhooks,
    /// No Bilibili protocol adapter is implemented or registered with the daemon.
    NoImplementedAdapter,
}

/// Current blockers, independent of credentials or OAuth configuration.
pub const BILIBILI_BLOCKERS: &[BilibiliBlocker] = &[
    BilibiliBlocker::ShopBaChatScopeAndAppApproval,
    BilibiliBlocker::ShopBaChatAccountConsentAndRecipientPolicy,
    BilibiliBlocker::SendMsgReceiveContractAndIntegration,
    BilibiliBlocker::OpenLiveroomDmEntitlementAndTargetScope,
    BilibiliBlocker::RestrictedDanmakuSendEligibilityAndPolicy,
    BilibiliBlocker::PublicIngressPausedForNonMessageWebhooks,
    BilibiliBlocker::NoImplementedAdapter,
];

/// Receive ingress available to this slice. No path is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundPath {
    /// No owner-approved local-only or outbound receive path is configured.
    None,
}

/// Capability gates for the Bilibili product channel.
///
/// This is static readiness metadata, not live authorization. It contains no
/// secrets and cannot become connected through configuration alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BilibiliCapabilities {
    pub receive: bool,
    pub send_text: bool,
    pub send_file: bool,
    pub download: bool,
    pub inbound_path: InboundPath,
}

impl Default for BilibiliCapabilities {
    fn default() -> Self {
        Self::current()
    }
}

impl BilibiliCapabilities {
    /// Current supported official slice: no message send or receive capability.
    pub const fn current() -> Self {
        Self {
            receive: false,
            send_text: false,
            send_file: false,
            download: false,
            inbound_path: InboundPath::None,
        }
    }

    /// Main Open Platform creator scopes must never enable emo messaging.
    pub const fn messaging_available(self) -> bool {
        self.receive || self.send_text || self.send_file || self.download
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_surfaces_are_not_enabled_for_emo() {
        for surface in [
            OfficialSurface::ShopBaChatSend,
            OfficialSurface::ShopBaChatSendMsgReceive,
            OfficialSurface::OfficialHostLiveroomDmReceive,
            OfficialSurface::RestrictedDanmakuSend,
            OfficialSurface::MainPlatformNonMessageWebhook,
            OfficialSurface::SeparateLivePlatformWssReceive,
        ] {
            assert!(!surface.enabled_for_emo());
        }
    }

    #[test]
    fn current_capabilities_fail_closed_without_an_inbound_path() {
        let capabilities = BilibiliCapabilities::current();
        assert!(!capabilities.receive);
        assert!(!capabilities.send_text);
        assert!(!capabilities.send_file);
        assert!(!capabilities.download);
        assert_eq!(capabilities.inbound_path, InboundPath::None);
        assert!(!capabilities.messaging_available());
    }

    #[test]
    fn default_is_identical_to_the_current_blocked_slice() {
        assert_eq!(
            BilibiliCapabilities::default(),
            BilibiliCapabilities::current()
        );
    }

    #[test]
    fn blockers_are_explicit_and_never_claim_readiness() {
        assert_eq!(
            BILIBILI_BLOCKERS,
            &[
                BilibiliBlocker::ShopBaChatScopeAndAppApproval,
                BilibiliBlocker::ShopBaChatAccountConsentAndRecipientPolicy,
                BilibiliBlocker::SendMsgReceiveContractAndIntegration,
                BilibiliBlocker::OpenLiveroomDmEntitlementAndTargetScope,
                BilibiliBlocker::RestrictedDanmakuSendEligibilityAndPolicy,
                BilibiliBlocker::PublicIngressPausedForNonMessageWebhooks,
                BilibiliBlocker::NoImplementedAdapter,
            ]
        );
    }
}
