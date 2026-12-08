//! Owner-only channel login over local IPC.
//!
//! The daemon drives the official login flow in-process. Responses carry only
//! the QR content, an opaque login id and a redacted status view: a credential
//! issued by the platform is installed straight into the channel's in-memory
//! session and never crosses IPC, logs, argv or the store.
//!
//! Authorization for this path is deliberately separate from the send
//! policy. A login is not an outbound action: gating it on `EMO_ALLOW_SEND`
//! would make the documented `EMO_WECHAT_ILINK=1`-only setup fail closed with
//! `policy_denied` before the owner could ever scan a QR code. Login requires
//! only that the channel is the WeChat iLink channel and that it is loaded,
//! which the daemon does exactly when the owner opted in with
//! `EMO_WECHAT_ILINK=1`. The send side keeps its own per-send confirmation and
//! authorization boundary unchanged.

use std::sync::Arc;

use emo_core::{Channel, EmoError};

use crate::ipc::{Response, ResponseBody};

/// Channel id whose official QR login is exposed over IPC.
pub const WECHAT_LOGIN_CHANNEL: &str = "wechat";

/// Decide whether the owner may drive the WeChat iLink login.
///
/// The channel must be present in the daemon's channel map, must report the
/// `wechat` id, and must actually implement the login surface. A loaded
/// channel is the owner's explicit `EMO_WECHAT_ILINK=1` opt-in: the daemon
/// never constructs this channel otherwise. The send policy
/// (`EMO_ALLOW_SEND` and the allowlists) is deliberately not consulted here,
/// because authorizing a login is not authorizing an outbound message.
pub fn permitted(channel: Option<&Arc<dyn Channel>>) -> bool {
    let Some(channel) = channel else {
        return false;
    };
    channel.id() == WECHAT_LOGIN_CHANNEL && channel.login().is_some()
}

fn unavailable(id: u64) -> Response {
    Response::error(
        id,
        "login_unavailable",
        "WeChat iLink is not enabled; set EMO_WECHAT_ILINK=1 and restart the daemon",
    )
}

fn error_code(error: &EmoError) -> &'static str {
    match error {
        EmoError::NotFound => "login_not_found",
        EmoError::InvalidInput(_) => "invalid_input",
        EmoError::NotPermitted => "policy_denied",
        EmoError::ChannelAuthorizationRevoked => "channel_authorization_revoked",
        _ => "login_failed",
    }
}

fn failure(id: u64, error: EmoError) -> Response {
    // EmoError display text for login paths is already credential-free.
    Response::error(id, error_code(&error), error.to_string())
}

/// Start a login. `permitted` is the daemon policy decision for the channel.
pub async fn start(id: u64, permitted: bool, channel: Option<Arc<dyn Channel>>) -> Response {
    // A missing channel means the login surface does not exist at all, which
    // is different from a policy denial: report it as unavailable so the
    // owner learns the channel is not enabled.
    let Some(channel) = channel else {
        return unavailable(id);
    };
    if !permitted {
        return failure(id, EmoError::NotPermitted);
    }
    let Some(login) = channel.login() else {
        return unavailable(id);
    };
    match login.login_start().await {
        Ok(start) => Response::new(id, ResponseBody::LoginStarted { start }),
        Err(error) => failure(id, error),
    }
}

/// Run one long-poll step for a pending login.
///
/// `charge_budget` is consulted before every long poll. Each poll is a
/// blocking network round trip, so an authorized client polling in a tight
/// loop would otherwise starve every other IPC client. `login_start` is not
/// charged: one owner-initiated QR fetch must never be rate-limited out.
pub async fn status(
    id: u64,
    permitted: bool,
    channel: Option<Arc<dyn Channel>>,
    login_id: &str,
    verify_code: Option<&str>,
    mut charge_budget: impl FnMut() -> Result<(), String>,
) -> Response {
    // A missing channel means the login surface does not exist at all, which
    // is different from a policy denial.
    let Some(channel) = channel else {
        return unavailable(id);
    };
    if !permitted {
        return failure(id, EmoError::NotPermitted);
    }
    let Some(login) = channel.login() else {
        return unavailable(id);
    };
    if let Err(message) = charge_budget() {
        return Response::error(id, "budget_exceeded", message);
    }
    match login.login_status(login_id, verify_code).await {
        Ok(status) => Response::new(id, ResponseBody::LoginStatus { status }),
        Err(error) => failure(id, error),
    }
}

/// Revoke and zeroize the in-memory session. Logout is always permitted so an
/// owner can drop a credential even after narrowing policy.
pub async fn logout(id: u64, channel: Option<Arc<dyn Channel>>) -> Response {
    let Some(channel) = channel else {
        return unavailable(id);
    };
    let Some(login) = channel.login() else {
        return unavailable(id);
    };
    match login.logout().await {
        Ok(()) => Response::new(id, ResponseBody::LoggedOut),
        Err(error) => failure(id, error),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;
    use async_trait::async_trait;
    use emo_core::{
        AttachmentRef, ChannelInfo, ChannelSender, EmoResult, EventSource, InboundMessage,
        LoginChannel, LoginStart, LoginStatusView, SecretBytes, SentRef,
    };

    /// A channel that implements the login surface, like the official iLink
    /// adapter. It never reaches the network.
    struct LoginFixtureChannel {
        id: &'static str,
        starts: AtomicUsize,
    }

    impl LoginFixtureChannel {
        fn new(id: &'static str) -> Arc<Self> {
            Arc::new(Self {
                id,
                starts: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl EventSource for LoginFixtureChannel {
        fn id(&self) -> &str {
            self.id
        }

        async fn next_event(&self) -> Option<InboundMessage> {
            None
        }
    }

    #[async_trait]
    impl ChannelSender for LoginFixtureChannel {
        async fn send_text(
            &self,
            _conversation_id: &str,
            _text: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::NotPermitted)
        }

        async fn send_file(
            &self,
            _conversation_id: &str,
            _file_name: &str,
            _bytes: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::NotPermitted)
        }

        async fn download_file(
            &self,
            _attachment: &AttachmentRef,
            _destination: &std::path::Path,
        ) -> EmoResult<u64> {
            Err(EmoError::NotPermitted)
        }
    }

    #[async_trait]
    impl Channel for LoginFixtureChannel {
        fn info(&self) -> ChannelInfo {
            ChannelInfo {
                id: self.id.into(),
                display_name: self.id.into(),
                connected: false,
                degraded: false,
                can_send_text: false,
                can_send_file: false,
                can_download: false,
                readiness: None,
            }
        }

        fn login(&self) -> Option<&dyn LoginChannel> {
            Some(self)
        }
    }

    #[async_trait]
    impl LoginChannel for LoginFixtureChannel {
        async fn login_start(&self) -> EmoResult<LoginStart> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(LoginStart {
                channel: self.id.into(),
                login_id: "fixture-login".into(),
                qr_url: "https://fixture.invalid/qr".into(),
                expires_in_ms: Some(60_000),
            })
        }

        async fn login_status(
            &self,
            _login_id: &str,
            _verify_code: Option<&str>,
        ) -> EmoResult<LoginStatusView> {
            Err(EmoError::NotFound)
        }

        async fn logout(&self) -> EmoResult<()> {
            Ok(())
        }
    }

    /// A channel that does not implement the login surface.
    struct PlainFixtureChannel;

    #[async_trait]
    impl EventSource for PlainFixtureChannel {
        fn id(&self) -> &str {
            WECHAT_LOGIN_CHANNEL
        }

        async fn next_event(&self) -> Option<InboundMessage> {
            None
        }
    }

    #[async_trait]
    impl ChannelSender for PlainFixtureChannel {
        async fn send_text(
            &self,
            _conversation_id: &str,
            _text: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::NotPermitted)
        }

        async fn send_file(
            &self,
            _conversation_id: &str,
            _file_name: &str,
            _bytes: &SecretBytes,
            _reply_to: Option<&str>,
        ) -> EmoResult<SentRef> {
            Err(EmoError::NotPermitted)
        }

        async fn download_file(
            &self,
            _attachment: &AttachmentRef,
            _destination: &std::path::Path,
        ) -> EmoResult<u64> {
            Err(EmoError::NotPermitted)
        }
    }

    #[async_trait]
    impl Channel for PlainFixtureChannel {
        fn info(&self) -> ChannelInfo {
            ChannelInfo {
                id: WECHAT_LOGIN_CHANNEL.into(),
                display_name: WECHAT_LOGIN_CHANNEL.into(),
                connected: false,
                degraded: false,
                can_send_text: false,
                can_send_file: false,
                can_download: false,
                readiness: None,
            }
        }
    }

    #[test]
    fn login_is_permitted_without_the_send_policy() {
        // The documented setup is `EMO_WECHAT_ILINK=1` only. The send policy
        // defaults to `allow_send: false`, and it must not gate the login.
        let channel: Arc<dyn Channel> = LoginFixtureChannel::new(WECHAT_LOGIN_CHANNEL);
        assert!(permitted(Some(&channel)));
    }

    #[test]
    fn login_is_denied_for_a_missing_or_wrong_channel() {
        assert!(!permitted(None));
        // A loaded channel with a different id is not the WeChat iLink
        // channel and must not drive the WeChat login surface.
        let other: Arc<dyn Channel> = LoginFixtureChannel::new("feishu");
        assert!(!permitted(Some(&other)));
        // A channel that does not implement the login surface cannot be
        // logged into even when its id matches.
        let plain: Arc<dyn Channel> = Arc::new(PlainFixtureChannel);
        assert!(!permitted(Some(&plain)));
    }

    #[tokio::test]
    async fn login_start_succeeds_under_the_documented_send_policy() {
        let channel: Arc<dyn Channel> = LoginFixtureChannel::new(WECHAT_LOGIN_CHANNEL);
        // The daemon's default policy denies sending. A login is not a send.
        let policy = emo_core::Policy::default();
        assert!(!policy.permits_channel(WECHAT_LOGIN_CHANNEL));

        let response = start(1, permitted(Some(&channel)), Some(channel.clone())).await;
        assert!(
            matches!(response.body, ResponseBody::LoginStarted { .. }),
            "expected a login start response, got {:?}",
            response.body
        );
    }

    #[tokio::test]
    async fn a_login_status_step_is_charged_to_the_budget() {
        let channel: Arc<dyn Channel> = LoginFixtureChannel::new(WECHAT_LOGIN_CHANNEL);
        let mut charged = 0;
        let response = status(
            1,
            permitted(Some(&channel)),
            Some(channel.clone()),
            "fixture-login",
            None,
            || {
                charged += 1;
                Ok(())
            },
        )
        .await;
        assert_eq!(charged, 1, "a status poll must consume budget");
        // The fixture channel rejects the status, which is fine: the point is
        // that the budget was consulted before the poll ran.
        assert!(matches!(response.body, ResponseBody::Error { .. }));
    }

    #[tokio::test]
    async fn an_exhausted_budget_stops_the_login_poll() {
        let channel: Arc<dyn Channel> = LoginFixtureChannel::new(WECHAT_LOGIN_CHANNEL);
        let response = status(
            1,
            permitted(Some(&channel)),
            Some(channel.clone()),
            "fixture-login",
            None,
            || Err("rate budget exceeded".to_owned()),
        )
        .await;
        match &response.body {
            ResponseBody::Error { code, message, .. } => {
                assert_eq!(code, "budget_exceeded");
                assert!(
                    !message.contains("token"),
                    "message must stay credential-free"
                );
            }
            other => panic!("expected a budget error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn login_start_is_not_charged_to_the_budget() {
        // One owner-initiated QR fetch must never be rate-limited out.
        let channel: Arc<dyn Channel> = LoginFixtureChannel::new(WECHAT_LOGIN_CHANNEL);
        let response = start(1, permitted(Some(&channel)), Some(channel.clone())).await;
        assert!(matches!(response.body, ResponseBody::LoginStarted { .. }));
    }
}
