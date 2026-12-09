//! The official WeChat Customer Service (微信客服) channel.
//!
//! This channel is the per-person path: it reads the chat messages of
//! different people in real time and lets the AI send a message to a chosen
//! person. The platform identifier for a person is `external_userid`; emo
//! never exposes it. The AI addresses a person by an opaque per-person ref
//! derived from the platform identifier, and the mapping lives in daemon
//! memory only.
//!
//! Inbound is the official two-step model: WeChat Customer Service POSTs a
//! signed, encrypted event callback to an owner-operated public HTTPS gateway,
//! which forwards the untouched request to emo's private local Unix ingress;
//! the adapter then pulls the actual messages with `kf/sync_msg`.
//!
//! Outbound is `kf/send_msg`, restricted to text, and only within the
//! official window: at most 5 messages per `(open_kfid, external_userid)`
//! session within 48 hours of that customer's last message. The quota is
//! enforced fail-closed before any request is made.

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelReadiness, ChannelSender, EmoError, EmoResult,
    EventSource, SecretBytes, SecretString, SendApprovalChannel, SendPreview, SentRef, hash_bytes,
    now_unix_ms,
};
use rand::Rng;

use crate::config::WeChatKfConfig;
use crate::identity::SendRefusal;
use crate::state::{CHANNEL_ID, DISPLAY_NAME, KfState, resolve_destination};
use crate::transport::{MAX_TEXT_BYTES, SendResult, TransportError, WeChatKfTransport};

/// The official text limit for one outbound message.
pub const MAX_OUTBOUND_TEXT_BYTES: usize = MAX_TEXT_BYTES;
/// Upper bound on pending approvals.
pub const APPROVAL_CAPACITY: usize = 128;
/// How long a prepared approval stays usable.
pub const APPROVAL_TTL: Duration = Duration::from_secs(5 * 60);

/// One pending owner approval for an outbound message.
struct PendingApproval {
    id: String,
    code: SecretString,
    conversation_id: String,
    body_hash: String,
    expires_at: Instant,
}

/// The WeChat Customer Service channel.
pub struct WeChatKfChannel {
    /// The official configuration. It is reference-counted and shared with the
    /// callback adapter, so a secret is never duplicated.
    config: Arc<WeChatKfConfig>,
    transport: Arc<dyn WeChatKfTransport>,
    /// The shared, in-memory state of this connection. It maps an opaque
    /// per-person ref to the canonical `external_userid` and enforces the
    /// official window and allowance. It is never written to disk.
    state: Arc<KfState>,
    /// Pending single-use owner approvals.
    approvals: Mutex<Vec<PendingApproval>>,
    connected: AtomicBool,
}

impl WeChatKfChannel {
    /// Build the channel from a validated configuration. No network I/O
    /// happens here; the daemon calls [`Channel::connect`] only after it owns
    /// the exclusive home lock.
    pub fn new(config: WeChatKfConfig) -> EmoResult<Arc<Self>> {
        let transport = Arc::new(crate::transport::HttpTransport::new(&config)?);
        Self::with_transport(config, transport, crate::runtime::DEFAULT_CONNECTION_ID)
    }

    /// Test seam: inject a transport. Construction still performs no network
    /// I/O and needs no real credential.
    #[doc(hidden)]
    pub fn with_transport(
        config: WeChatKfConfig,
        transport: Arc<dyn WeChatKfTransport>,
        connection_id: &str,
    ) -> EmoResult<Arc<Self>> {
        let state = KfState::new(
            crate::identity::registry_secret(config.callback_token().as_bytes()),
            connection_id,
        );
        Self::with_state(config, transport, state)
    }

    /// Build the channel around an existing shared state.
    ///
    /// The callback adapter and the channel adapter share one state object, so
    /// a message pulled after a callback and a send prepared later address the
    /// same per-person registry.
    #[doc(hidden)]
    pub fn with_state(
        config: WeChatKfConfig,
        transport: Arc<dyn WeChatKfTransport>,
        state: Arc<KfState>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        Ok(Arc::new(Self {
            config: Arc::new(config),
            transport,
            state,
            approvals: Mutex::new(Vec::new()),
            connected: AtomicBool::new(false),
        }))
    }

    /// Build the channel around an already reference-counted configuration.
    #[doc(hidden)]
    pub fn with_shared(
        config: Arc<WeChatKfConfig>,
        transport: Arc<dyn WeChatKfTransport>,
        state: Arc<KfState>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        Ok(Arc::new(Self {
            config,
            transport,
            state,
            approvals: Mutex::new(Vec::new()),
            connected: AtomicBool::new(false),
        }))
    }

    pub fn config(&self) -> &Arc<WeChatKfConfig> {
        &self.config
    }

    /// The shared state of this connection.
    pub fn state(&self) -> &Arc<KfState> {
        &self.state
    }

    /// The transport of this connection.
    pub fn transport(&self) -> &Arc<dyn WeChatKfTransport> {
        &self.transport
    }

    /// Pull one page of official messages and turn the customer messages into
    /// inbound events.
    ///
    /// A human agent's send (`origin = 5`) is counted against the official
    /// allowance even though it is not forwarded as a message: the customer
    /// can see it, so it consumes the same five-message budget.
    pub async fn pull_once(
        &self,
        cursor: Option<&str>,
        callback_token: &str,
    ) -> Result<Vec<emo_webhook::WebhookEvent>, TransportError> {
        crate::runtime::pull_once(
            &self.transport,
            &self.state,
            self.config.open_kfid(),
            callback_token,
            cursor,
            crate::runtime::DEFAULT_CONNECTION_ID,
        )
        .await
    }

    /// Check the official window and allowance without consuming anything.
    pub fn check_send_allowed(&self, person_ref: &str) -> Result<(), SendRefusal> {
        self.state.check_send(person_ref)
    }
}

#[async_trait]
impl EventSource for WeChatKfChannel {
    fn id(&self) -> &str {
        CHANNEL_ID
    }

    async fn next_event(&self) -> Option<emo_core::InboundMessage> {
        // Inbound arrives through the shared private Unix webhook ingress and
        // the official pull the adapter performs after a verified callback.
        // This source never fabricates an event and never opens a listener.
        std::future::pending().await
    }

    async fn shutdown(&self) {
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for WeChatKfChannel {
    async fn send_text(
        &self,
        _conversation_id: &str,
        _text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        // Every outbound message needs an explicit, single-use owner approval
        // bound to the channel, the destination, and the body.
        Err(EmoError::SendConfirmationRequired)
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::Channel(
            "WeChat Customer Service supports text sends only in this slice".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "WeChat Customer Service attachment download is not implemented".into(),
        ))
    }
}

#[async_trait]
impl SendApprovalChannel for WeChatKfChannel {
    async fn prepare_send(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
    ) -> EmoResult<SendPreview> {
        resolve_destination(&self.state, conversation_id)?;
        // The official window and allowance are checked before an approval is
        // minted, so the owner is never asked to approve a send the platform
        // would refuse. The check is repeated at send time, where it is
        // authoritative.
        self.state
            .check_send(conversation_id)
            .map_err(|refusal| EmoError::Channel(refusal.message().to_owned()))?;
        let value = std::str::from_utf8(text.as_bytes()).map_err(|_| {
            EmoError::InvalidInput("WeChat Customer Service text must be UTF-8".into())
        })?;
        if value.is_empty() {
            return Err(EmoError::InvalidInput(
                "WeChat Customer Service text is empty".into(),
            ));
        }
        if value.len() > MAX_OUTBOUND_TEXT_BYTES {
            return Err(EmoError::MessageTooLarge {
                size: value.len(),
                limit: MAX_OUTBOUND_TEXT_BYTES,
            });
        }
        let id = opaque_id("approval");
        let code = opaque_id("confirm");
        let expires_at = Instant::now() + APPROVAL_TTL;
        let mut approvals = self.approvals.lock().unwrap();
        approvals.retain(|approval| approval.expires_at > Instant::now());
        if approvals.len() >= APPROVAL_CAPACITY {
            return Err(EmoError::Unavailable);
        }
        approvals.push(PendingApproval {
            id: id.clone(),
            code: SecretString::from(code.clone()),
            conversation_id: conversation_id.to_owned(),
            body_hash: hash_bytes(text.as_bytes()),
            expires_at,
        });
        Ok(SendPreview {
            channel: CHANNEL_ID.into(),
            conversation_id: conversation_id.into(),
            // The destination is the opaque per-person ref. The raw platform
            // identifier is never displayed.
            target_display: conversation_id.into(),
            body_size: text.len(),
            body_hash: hash_bytes(text.as_bytes()),
            approval_id: id,
            confirmation_code: SecretString::from(code),
            expires_unix_ms: now_unix_ms() + APPROVAL_TTL.as_millis() as i64,
        })
    }

    async fn validate_send_confirmation(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<()> {
        resolve_destination(&self.state, conversation_id)?;
        let approvals = self.approvals.lock().unwrap();
        let approval = approvals
            .iter()
            .find(|approval| approval.id == approval_id)
            .ok_or(EmoError::InvalidSendConfirmation)?;
        if approval.expires_at <= Instant::now()
            || approval.conversation_id != conversation_id
            || approval.body_hash != hash_bytes(text.as_bytes())
            || approval.code.as_str() != confirmation_code
        {
            return Err(EmoError::InvalidSendConfirmation);
        }
        Ok(())
    }

    async fn send_text_confirmed_with_admission<'a>(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
        admit: Box<dyn FnOnce() -> EmoResult<()> + Send + 'a>,
    ) -> EmoResult<SentRef> {
        self.validate_send_confirmation(conversation_id, text, approval_id, confirmation_code)
            .await?;
        {
            let mut approvals = self.approvals.lock().unwrap();
            let index = approvals
                .iter()
                .position(|approval| approval.id == approval_id)
                .ok_or(EmoError::InvalidSendConfirmation)?;
            let approval = &approvals[index];
            if approval.expires_at <= Instant::now()
                || approval.conversation_id != conversation_id
                || approval.body_hash != hash_bytes(text.as_bytes())
                || approval.code.as_str() != confirmation_code
            {
                return Err(EmoError::InvalidSendConfirmation);
            }
            approvals.remove(index);
        }
        admit()?;
        self.send_confirmed_internal(conversation_id, text).await
    }

    async fn send_text_confirmed(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<SentRef> {
        self.send_text_confirmed_with_admission(
            conversation_id,
            text,
            approval_id,
            confirmation_code,
            Box::new(|| Ok(())),
        )
        .await
    }
}

impl WeChatKfChannel {
    /// Perform the official send, after the allowance has been checked.
    async fn send_confirmed_internal(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
    ) -> EmoResult<SentRef> {
        let person_ref = resolve_destination(&self.state, conversation_id)?;
        let value = std::str::from_utf8(text.as_bytes()).map_err(|_| {
            EmoError::InvalidInput("WeChat Customer Service text must be UTF-8".into())
        })?;
        if value.is_empty() || value.len() > MAX_OUTBOUND_TEXT_BYTES {
            return Err(EmoError::InvalidInput(
                "WeChat Customer Service text is empty or too long".into(),
            ));
        }
        // The official window and allowance are checked fail-closed before
        // any request is made. A refusal never reaches the transport.
        //
        // The registry is expired first, so the check runs against a state
        // that has already forgotten the people whose window closed. Without
        // this, a mapping that outlived its window would still be *refused*
        // by the check but would stay in memory, and the docs' claim that the
        // registry expires with the window would not hold.
        self.state.expire();
        self.state
            .check_send(&person_ref)
            .map_err(|refusal| EmoError::Channel(refusal.message().to_owned()))?;
        let (open_kfid, external_userid) = self
            .state
            .resolve_person(&person_ref)
            .ok_or(EmoError::NotFound)?;
        let token = self.transport.access_token().await?;
        let msgid = outbound_msgid();
        let result: SendResult = self
            .transport
            .send_msg(token.as_str(), &open_kfid, &external_userid, &msgid, value)
            .await
            .map_err(|error| match error {
                // The platform's own window and allowance codes are the
                // authoritative answer. emo reports them as a closed window
                // or an exhausted allowance rather than a generic failure.
                TransportError::Api { code } if is_quota_code(code) => {
                    EmoError::Channel(SendRefusal::QuotaExhausted.message().to_owned())
                }
                TransportError::Api { code } if is_window_code(code) => {
                    EmoError::Channel(SendRefusal::WindowClosed.message().to_owned())
                }
                error => EmoError::from(error),
            })?;
        // The customer can now see this message, so it consumes the official
        // per-session allowance.
        self.state.record_sent(&person_ref);
        Ok(SentRef {
            channel: CHANNEL_ID.into(),
            conversation_id: conversation_id.into(),
            message_id: result.msgid,
            timestamp: now_unix_ms(),
            size: value.len(),
        })
    }
}

/// The official code for "too many messages for this customer".
fn is_quota_code(code: i64) -> bool {
    code == crate::transport::errcode::MESSAGE_COUNT_LIMIT
}

/// The official code for "outside the allowed time window".
fn is_window_code(code: i64) -> bool {
    code == crate::transport::errcode::MESSAGE_TIME_LIMIT
        || code == crate::transport::errcode::NO_CUSTOMER_MESSAGE_IN_WINDOW
}

#[async_trait]
impl Channel for WeChatKfChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: CHANNEL_ID.into(),
            display_name: DISPLAY_NAME.into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            // The official contract is implemented and fixture-tested, but no
            // real WeChat Customer Service tenant has been used. The channel
            // therefore reports "implemented but unverified" rather than
            // claiming a live round trip.
            readiness: Some(ChannelReadiness::ImplementedButUnverified),
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        self.connected.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn send_approval(&self) -> Option<&dyn SendApprovalChannel> {
        Some(self)
    }
}

/// An unguessable opaque identifier.
fn opaque_id(prefix: &str) -> String {
    let mut bytes = [0_u8; 16];
    rand::rng().fill(&mut bytes);
    format!("{prefix}_{}", hex::encode(bytes))
}

/// Build one official outbound `msgid`.
///
/// The official limit is **32 bytes** with the charset `[0-9a-zA-Z_-]`; a
/// longer value is refused by the platform with `errcode 40058`
/// (`msgid exceed max length`), which would fail every single outbound
/// message.
///
/// The previous value was `format!("kf_{}", opaque_id("msg"))` — `kf_` plus
/// `msg_` plus 32 hexadecimal characters — **39 bytes**, seven over the
/// official limit. This builds `kf_` plus 24 hexadecimal characters — 27
/// bytes — so it satisfies the limit with room to spare, and the assertions
/// below keep it that way if the format is ever changed.
///
/// The identifier is unique per send: it carries 96 random bits, and the
/// official `msgid` only has to be unique within one customer-service account.
fn outbound_msgid() -> String {
    let mut bytes = [0_u8; 12];
    rand::rng().fill(&mut bytes);
    let msgid = format!("kf_{}", hex::encode(bytes));
    debug_assert!(crate::transport::valid_msgid(&msgid));
    debug_assert!(msgid.len() <= crate::transport::MAX_MSGID_BYTES);
    msgid
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{SyncedMessage, SyncedPage, TransportError};
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;
    use zeroize::Zeroizing;

    /// A transport that records what it was asked to do.
    struct FakeTransport {
        sends: StdMutex<Vec<(String, String, String)>>,
        sync_pages: StdMutex<Vec<SyncedPage>>,
        send_error: StdMutex<Option<TransportError>>,
    }

    impl FakeTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                sends: StdMutex::new(Vec::new()),
                sync_pages: StdMutex::new(Vec::new()),
                send_error: StdMutex::new(None),
            })
        }
    }

    #[async_trait]
    impl WeChatKfTransport for FakeTransport {
        async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
            Ok(Zeroizing::new("synthetic-token".into()))
        }

        async fn sync_msg(
            &self,
            _token: &str,
            _cursor: Option<&str>,
            _callback_token: &str,
            _open_kfid: &str,
        ) -> Result<SyncedPage, TransportError> {
            let mut pages = self.sync_pages.lock().unwrap();
            if pages.is_empty() {
                return Ok(SyncedPage::default());
            }
            Ok(pages.remove(0))
        }

        async fn send_msg(
            &self,
            _token: &str,
            open_kfid: &str,
            external_userid: &str,
            msgid: &str,
            _text: &str,
        ) -> Result<SendResult, TransportError> {
            if let Some(error) = self.send_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.sends.lock().unwrap().push((
                open_kfid.to_owned(),
                external_userid.to_owned(),
                msgid.to_owned(),
            ));
            Ok(SendResult {
                msgid: msgid.to_owned(),
            })
        }
    }

    fn test_config() -> WeChatKfConfig {
        WeChatKfConfig::new(
            "ww-synthetic-corp",
            "synthetic-secret",
            "syntheticToken",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
            "wkSYNTHETIC",
        )
    }

    fn channel(transport: Arc<FakeTransport>) -> Arc<WeChatKfChannel> {
        WeChatKfChannel::with_transport(test_config(), transport, "kf-main").unwrap()
    }

    fn customer_message(external_userid: &str, origin: i64) -> SyncedMessage {
        SyncedMessage {
            msgid: format!("msg-{external_userid}-{origin}"),
            open_kfid: "wkSYNTHETIC".into(),
            external_userid: external_userid.into(),
            send_time: emo_core::now_unix_ms() / 1_000,
            origin,
            servicer_userid: None,
            msgtype: "text".into(),
            text: Some("hello".into()),
        }
    }

    #[tokio::test]
    async fn a_direct_send_is_refused_without_an_owner_approval() {
        let channel = channel(FakeTransport::new());
        let error = channel
            .send_text("opaque_x", &SecretBytes::from_text("hello"), None)
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::SendConfirmationRequired));
    }

    /// Every msgid that reaches the platform must satisfy the official bound.
    ///
    /// The platform refuses a longer value with `errcode 40058`, which would
    /// fail every single outbound message. The previous generator produced a
    /// 39-byte value — seven over the official limit.
    #[tokio::test]
    async fn every_outbound_msgid_satisfies_the_official_bound() {
        let transport = FakeTransport::new();
        let channel = channel(transport.clone());
        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 3)],
            next_cursor: None,
            has_more: false,
        });
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        let person = events[0].envelope.sender_ref.clone().unwrap();
        for _ in 0..3 {
            let preview = approve(&channel, &person).await;
            channel
                .send_text_confirmed(
                    &person,
                    &SecretBytes::from_text("hello"),
                    &preview.approval_id,
                    preview.confirmation_code.as_str(),
                )
                .await
                .expect("the send must succeed");
        }
        assert_eq!(transport.sends.lock().unwrap().len(), 3);
        for (_, _, msgid) in transport.sends.lock().unwrap().iter() {
            assert!(
                msgid.len() <= crate::transport::MAX_MSGID_BYTES,
                "the msgid {msgid} is longer than the official 32-byte limit"
            );
            assert!(
                crate::transport::valid_msgid(msgid),
                "the msgid {msgid} breaks the official charset"
            );
        }
    }

    /// A body longer than the official limit is refused locally.
    ///
    /// The platform silently truncates such a body, so the body the owner
    /// approved and the body the customer receives would differ. The refusal
    /// must happen before an approval is minted, so the owner is never asked
    /// to approve a body the platform would truncate.
    #[tokio::test]
    async fn a_body_longer_than_the_official_limit_is_refused_locally() {
        let transport = FakeTransport::new();
        let channel = channel(transport.clone());
        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 3)],
            next_cursor: None,
            has_more: false,
        });
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        let person = events[0].envelope.sender_ref.clone().unwrap();

        let too_long = "a".repeat(crate::transport::MAX_TEXT_BYTES + 1);
        // The approval is refused outright.
        let error = channel
            .prepare_send(&person, &SecretBytes::from_text(&too_long))
            .await
            .unwrap_err();
        assert!(
            matches!(error, EmoError::MessageTooLarge { .. }),
            "unexpected refusal: {error}"
        );
        assert!(transport.sends.lock().unwrap().is_empty());

        // A body exactly at the official limit is still accepted.
        let exact = "a".repeat(crate::transport::MAX_TEXT_BYTES);
        let preview = channel
            .prepare_send(&person, &SecretBytes::from_text(&exact))
            .await
            .expect("a body at the official limit must be preparable");
        assert_eq!(preview.body_size, crate::transport::MAX_TEXT_BYTES);
    }

    /// The old limit was eight times the official one.
    ///
    /// 2048 bytes is the official bound; 16384 was emo's own headroom, and
    /// the platform would have silently truncated anything between them.
    #[test]
    fn the_previous_text_limit_would_have_been_truncated_by_the_platform() {
        assert_eq!(crate::transport::MAX_TEXT_BYTES, 2048);
        // The body the old limit accepted, and the platform would have
        // silently shortened.
        let old_limit_body = "a".repeat(16 * 1024);
        assert!(
            old_limit_body.len() > crate::transport::MAX_TEXT_BYTES,
            "the old limit was eight times the official one"
        );
    }

    /// The previous generator was 39 bytes — seven over the official limit.
    ///
    /// This is the regression guard for that specific defect: the length is
    /// asserted against the raw format the code used to build.
    #[test]
    fn the_previous_msgid_format_would_have_been_refused_by_the_platform() {
        // `format!("kf_{}", opaque_id("msg"))` — the removed generator.
        let mut bytes = [0_u8; 16];
        rand::rng().fill(&mut bytes);
        let removed = format!("kf_msg_{}", hex::encode(bytes));
        assert_eq!(removed.len(), 39, "the removed generator was 39 bytes");
        assert!(
            !crate::transport::valid_msgid(&removed),
            "the removed generator must be refused by the local gate"
        );
        // The current generator fits.
        let current = outbound_msgid();
        assert!(
            current.len() <= crate::transport::MAX_MSGID_BYTES,
            "the current msgid {current} is longer than the official limit"
        );
    }

    #[tokio::test]
    async fn a_file_send_is_refused() {
        let channel = channel(FakeTransport::new());
        let error = channel
            .send_file("opaque_x", "a.txt", &SecretBytes::from_text("hello"), None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("text sends only"));
    }

    #[tokio::test]
    async fn a_pull_turns_a_customer_message_into_an_event() {
        let transport = FakeTransport::new();
        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 3)],
            next_cursor: Some("cursor-1".into()),
            has_more: false,
        });
        let channel = channel(transport);
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        let person = events[0].envelope.sender_ref.clone().unwrap();
        assert!(person.starts_with(crate::identity::PERSON_REF_PREFIX));
    }

    #[tokio::test]
    async fn a_human_agent_message_consumes_the_allowance_but_is_not_forwarded() {
        let transport = FakeTransport::new();
        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 3)],
            next_cursor: None,
            has_more: false,
        });
        let channel = channel(transport.clone());
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        let person = events[0].envelope.sender_ref.clone().unwrap();
        assert_eq!(channel.state().sent_count(&person), Some(0));

        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 5)],
            next_cursor: None,
            has_more: false,
        });
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        assert!(events.is_empty());
        assert_eq!(channel.state().sent_count(&person), Some(1));
    }

    /// Prepare a send for one known person and return the approval.
    async fn approve(channel: &WeChatKfChannel, person: &str) -> SendPreview {
        channel
            .prepare_send(person, &SecretBytes::from_text("hello"))
            .await
            .expect("a known person must be preparable")
    }

    #[tokio::test]
    async fn a_send_to_an_unknown_person_is_refused_without_a_transport_request() {
        let transport = FakeTransport::new();
        let channel = channel(transport.clone());
        let person = "opaque_0000000000000000000000000000000000000000000000000000000000000000";
        let error = channel
            .prepare_send(person, &SecretBytes::from_text("hello"))
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::NotFound));
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_approval_is_single_use() {
        let transport = FakeTransport::new();
        let channel = channel(transport.clone());
        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 3)],
            next_cursor: None,
            has_more: false,
        });
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        let person = events[0].envelope.sender_ref.clone().unwrap();
        let preview = approve(&channel, &person).await;
        let body = SecretBytes::from_text("hello");
        let first = channel
            .send_text_confirmed(
                &person,
                &body,
                &preview.approval_id,
                preview.confirmation_code.as_str(),
            )
            .await;
        assert!(first.is_ok());
        // The same approval must not send a second message.
        let second = channel
            .send_text_confirmed(
                &person,
                &body,
                &preview.approval_id,
                preview.confirmation_code.as_str(),
            )
            .await;
        assert!(matches!(second, Err(EmoError::InvalidSendConfirmation)));
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_approval_does_not_transfer_to_another_body_or_destination() {
        let transport = FakeTransport::new();
        let channel = channel(transport.clone());
        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 3)],
            next_cursor: None,
            has_more: false,
        });
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        let person = events[0].envelope.sender_ref.clone().unwrap();
        let preview = approve(&channel, &person).await;
        // A different body does not match the approval's body hash.
        let other = SecretBytes::from_text("goodbye");
        assert!(matches!(
            channel
                .send_text_confirmed(
                    &person,
                    &other,
                    &preview.approval_id,
                    preview.confirmation_code.as_str(),
                )
                .await,
            Err(EmoError::InvalidSendConfirmation)
        ));
        // A wrong confirmation code does not match either.
        assert!(matches!(
            channel
                .send_text_confirmed(
                    &person,
                    &SecretBytes::from_text("hello"),
                    &preview.approval_id,
                    "wrong-code",
                )
                .await,
            Err(EmoError::InvalidSendConfirmation)
        ));
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_five_message_allowance_is_enforced_fail_closed() {
        let transport = FakeTransport::new();
        let channel = channel(transport.clone());
        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 3)],
            next_cursor: None,
            has_more: false,
        });
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        let person = events[0].envelope.sender_ref.clone().unwrap();
        // An approval minted while the allowance was still open. It stays
        // pending while the allowance is spent, so the send-time check is
        // exercised on its own.
        let stale = approve(&channel, &person).await;
        for index in 0..crate::identity::CUSTOMER_MESSAGE_QUOTA {
            let preview = approve(&channel, &person).await;
            channel
                .send_text_confirmed(
                    &person,
                    &SecretBytes::from_text("hello"),
                    &preview.approval_id,
                    preview.confirmation_code.as_str(),
                )
                .await
                .unwrap_or_else(|error| panic!("send {index} must succeed: {error}"));
        }
        // The sixth message exceeds the official allowance. The refusal
        // happens before any request reaches the platform.
        let error = channel
            .send_text_confirmed(
                &person,
                &SecretBytes::from_text("hello"),
                &stale.approval_id,
                stale.confirmation_code.as_str(),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("5-message allowance"),
            "unexpected refusal: {error}"
        );
        // A fresh approval is not even minted once the allowance is spent, so
        // the owner is never asked to approve an impossible send.
        let refused = channel
            .prepare_send(&person, &SecretBytes::from_text("hello"))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("5-message allowance"),
            "unexpected refusal: {refused}"
        );
        assert_eq!(transport.sends.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn a_human_agent_send_counts_against_the_same_allowance() {
        let transport = FakeTransport::new();
        let channel = channel(transport.clone());
        transport.sync_pages.lock().unwrap().push(SyncedPage {
            messages: vec![customer_message("wm1", 3)],
            next_cursor: None,
            has_more: false,
        });
        let events = channel
            .pull_once(None, "synthetic-callback-token")
            .await
            .unwrap();
        let person = events[0].envelope.sender_ref.clone().unwrap();
        // Four human-agent sends are observed through the official pull.
        for _ in 0..4 {
            transport.sync_pages.lock().unwrap().push(SyncedPage {
                messages: vec![customer_message("wm1", 5)],
                next_cursor: None,
                has_more: false,
            });
            channel
                .pull_once(None, "synthetic-callback-token")
                .await
                .unwrap();
        }
        assert_eq!(channel.state().sent_count(&person), Some(4));
        // One message is left in the official five-message pool. The approval
        // is minted while that last message is still allowed.
        let preview = approve(&channel, &person).await;
        channel
            .send_text_confirmed(
                &person,
                &SecretBytes::from_text("hello"),
                &preview.approval_id,
                preview.confirmation_code.as_str(),
            )
            .await
            .expect("the fifth message is still allowed");
        // The pool is now empty, even though emo sent only one of them. A
        // fresh approval is refused outright: the owner is never asked to
        // approve a send the platform would refuse.
        let refused = channel
            .prepare_send(&person, &SecretBytes::from_text("hello"))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("5-message allowance"),
            "unexpected refusal: {refused}"
        );
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
    }
}
