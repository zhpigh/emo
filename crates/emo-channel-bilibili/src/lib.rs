//! Fail-closed Bilibili official-platform capability state.
//!
//! This crate deliberately does not connect to Bilibili or register a live
//! daemon channel. The main Open Platform documents creator/account/data APIs,
//! not message send/receive. Its webhook events are authorization/video events
//! and require a public HTTPS callback, which is not approved. The separate Live
//! Open Platform has an outbound WSS danmaku receive path, but it requires its
//! own approved application, credentials and protocol implementation. None of
//! those facts establishes a supported emo messaging channel in this slice.

/// Official Bilibili surfaces considered by the capability review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfficialSurface {
    /// Main Open Platform OAuth and signed creator/account/data APIs.
    MainOpenPlatform,
    /// Main Open Platform public HTTPS authorization/video webhooks.
    MainOpenPlatformWebhook,
    /// Separate Live Open Platform outbound WSS connection.
    LiveOpenPlatformWss,
}

impl OfficialSurface {
    /// No reviewed surface provides an approved emo message channel today.
    pub const fn messaging_available(self) -> bool {
        false
    }
}

/// Stable, non-secret blockers for enabling a Bilibili message channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BilibiliBlocker {
    /// No official main Open Platform messaging send/receive API was verified.
    NoOfficialMessagingApi,
    /// Main Open Platform callbacks need public HTTPS ingress, which is paused.
    PublicIngressPaused,
    /// The separate Live Open Platform needs an owner-approved integration.
    LiveIntegrationNotApproved,
    /// No protocol adapter is implemented or registered with the daemon.
    NoImplementedAdapter,
}

/// Current blockers, independent of credentials or OAuth scope configuration.
pub const BILIBILI_BLOCKERS: &[BilibiliBlocker] = &[
    BilibiliBlocker::NoOfficialMessagingApi,
    BilibiliBlocker::PublicIngressPaused,
    BilibiliBlocker::LiveIntegrationNotApproved,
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
    fn every_reviewed_official_surface_lacks_an_approved_messaging_channel() {
        for surface in [
            OfficialSurface::MainOpenPlatform,
            OfficialSurface::MainOpenPlatformWebhook,
            OfficialSurface::LiveOpenPlatformWss,
        ] {
            assert!(!surface.messaging_available());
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
                BilibiliBlocker::NoOfficialMessagingApi,
                BilibiliBlocker::PublicIngressPaused,
                BilibiliBlocker::LiveIntegrationNotApproved,
                BilibiliBlocker::NoImplementedAdapter,
            ]
        );
    }
}
