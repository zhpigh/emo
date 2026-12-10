use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, EventSource,
    InboundMessage, SecretBytes, SendApprovalChannel, SendPreview, SentRef, hash_bytes,
    now_unix_ms,
};
use zeroize::Zeroizing;

use crate::config::{WhatsAppConfig, normalize_destination};
use crate::contacts::{ContactRegistry, ContactResolution};
use crate::transport::{HttpTransport, MAX_TEXT_BYTES, MAX_TEXT_CHARS, WhatsAppTransport};

/// Upper bound on pending approvals held in memory.
pub const APPROVAL_CAPACITY: usize = 128;

/// Lifetime of one prepared send approval.
pub const APPROVAL_TTL: Duration = Duration::from_secs(5 * 60);

/// One prepared send awaiting an explicit owner confirmation.
///
/// The approval is bound to the channel, the canonical destination, and the
/// body hash. It is single-use: consuming it removes it.
struct PendingApproval {
    id: String,
    code: Zeroizing<String>,
    destination: String,
    body_hash: String,
    expires_at: Instant,
}

pub struct WhatsAppChannel {
    phone_number_id: String,
    graph_version: String,
    allowed_recipients: Zeroizing<Vec<String>>,
    send_authorized: bool,
    transport: Arc<dyn WhatsAppTransport>,
    connected: AtomicBool,
    /// Memory-only contact registry shared with the webhook adapter, so a
    /// confirmed send can be routed to the person who actually wrote.
    contacts: Arc<ContactRegistry>,
    /// The webhook connection id this channel's inbound arrives on. It scopes
    /// contact resolution so one account cannot route to another account's
    /// contact.
    connection_id: String,
    approvals: std::sync::Mutex<Vec<PendingApproval>>,
}

impl WhatsAppChannel {
    pub fn new(config: WhatsAppConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (access_token, phone_number_id, graph_version, allowed_recipients, send_authorized) =
            config.into_parts();
        let transport = Arc::new(HttpTransport::new(access_token)?);
        Self::with_transport_parts(
            phone_number_id,
            graph_version,
            allowed_recipients,
            send_authorized,
            transport,
            Arc::new(ContactRegistry::new()),
            String::new(),
        )
    }

    /// Test seam: construction performs no network I/O and needs no credentials.
    #[doc(hidden)]
    pub fn with_transport(
        config: WhatsAppConfig,
        transport: Arc<dyn WhatsAppTransport>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (_, phone_number_id, graph_version, allowed_recipients, send_authorized) =
            config.into_parts();
        Self::with_transport_parts(
            phone_number_id,
            graph_version,
            allowed_recipients,
            send_authorized,
            transport,
            Arc::new(ContactRegistry::new()),
            String::new(),
        )
    }

    /// Build a production channel that shares a contact registry with the
    /// webhook adapter and scopes contact resolution to one webhook
    /// connection.
    ///
    /// The registry is memory-only. It is never persisted and never written to
    /// a log.
    pub fn with_shared_contacts(
        config: WhatsAppConfig,
        contacts: Arc<ContactRegistry>,
        connection_id: String,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (access_token, phone_number_id, graph_version, allowed_recipients, send_authorized) =
            config.into_parts();
        let transport = Arc::new(HttpTransport::new(access_token)?);
        Self::with_transport_parts(
            phone_number_id,
            graph_version,
            allowed_recipients,
            send_authorized,
            transport,
            contacts,
            connection_id,
        )
    }

    /// Build a channel that shares a contact registry with the webhook adapter
    /// and scopes contact resolution to one webhook connection.
    ///
    /// The registry is memory-only. It is never persisted and never written to
    /// a log.
    #[doc(hidden)]
    pub fn with_contacts(
        config: WhatsAppConfig,
        transport: Arc<dyn WhatsAppTransport>,
        contacts: Arc<ContactRegistry>,
        connection_id: String,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (_, phone_number_id, graph_version, allowed_recipients, send_authorized) =
            config.into_parts();
        Self::with_transport_parts(
            phone_number_id,
            graph_version,
            allowed_recipients,
            send_authorized,
            transport,
            contacts,
            connection_id,
        )
    }

    fn with_transport_parts(
        phone_number_id: String,
        graph_version: String,
        allowed_recipients: Zeroizing<Vec<String>>,
        send_authorized: bool,
        transport: Arc<dyn WhatsAppTransport>,
        contacts: Arc<ContactRegistry>,
        connection_id: String,
    ) -> EmoResult<Arc<Self>> {
        Ok(Arc::new(Self {
            phone_number_id,
            graph_version,
            allowed_recipients,
            send_authorized,
            transport,
            connected: AtomicBool::new(false),
            contacts,
            connection_id,
            approvals: std::sync::Mutex::new(Vec::new()),
        }))
    }

    fn allows_destination(&self, destination: &str) -> bool {
        self.allowed_recipients
            .iter()
            .any(|allowed| allowed == destination)
    }

    /// Resolve one opaque contact reference to the canonical destination this
    /// channel may send to.
    ///
    /// The reference must have been learned on this channel's own webhook
    /// connection and connected phone-number id, and its customer-service
    /// window must still be open. An unknown reference is never sendable.
    fn resolve_contact(&self, opaque_contact_ref: &str) -> EmoResult<String> {
        if opaque_contact_ref.is_empty() {
            return Err(EmoError::InvalidInput(
                "WhatsApp contact reference must not be empty".into(),
            ));
        }
        // A canonical phone target is still accepted here so an owner can send
        // to an allowlisted contact that has not written yet, but only when
        // the customer-service window for that contact is open. The registry
        // is the authority on that window.
        let resolution = self.contacts.resolve_for_send(
            &self.connection_id,
            &self.phone_number_id,
            opaque_contact_ref,
        );
        match resolution {
            ContactResolution::Resolved(destination) => Ok(destination),
            ContactResolution::WindowClosed => Err(EmoError::Channel(
                "WhatsApp free-form send is outside the 24-hour customer-service window; \
                 Meta requires an approved message template, which this slice does not implement"
                    .into(),
            )),
            ContactResolution::Unknown => Err(EmoError::Channel(
                "WhatsApp contact reference is unknown for this connection and phone number; \
                 the contact must write before a reply can be addressed to them"
                    .into(),
            )),
        }
    }

    /// Marks the configured outbound adapter ready after the daemon holds its
    /// exclusive home lock. No platform request is made during `connect`.
    pub async fn connect(&self) -> EmoResult<()> {
        self.connected.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn shutdown(&self) {
        self.connected.store(false, Ordering::SeqCst);
    }

    async fn send_confirmed_internal(
        &self,
        destination: &str,
        contact_ref: &str,
        text: &SecretBytes,
    ) -> EmoResult<SentRef> {
        let to = normalize_destination(destination)?;
        if !self.send_authorized || !self.allows_destination(destination) {
            return Err(EmoError::Channel(
                "WhatsApp send is not explicitly authorized for this recipient".into(),
            ));
        }
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("WhatsApp text must be UTF-8".into()))?;
        if text.is_empty() || text.len() > MAX_TEXT_BYTES || text.chars().count() > MAX_TEXT_CHARS {
            return Err(EmoError::InvalidInput(format!(
                "WhatsApp text must contain 1..={MAX_TEXT_CHARS} characters and at most {MAX_TEXT_BYTES} UTF-8 bytes"
            )));
        }
        let message_id = self
            .transport
            .send_text(&self.phone_number_id, &self.graph_version, to, text)
            .await?;
        Ok(SentRef {
            channel: self.id().into(),
            // The sent reference carries the opaque contact reference, never
            // the canonical phone number. The phone number stays inside this
            // adapter and inside the daemon's memory-only registry: it must
            // not reach the task fact on disk, the CLI output the AI reads, or
            // the daemon's outbound log lines.
            conversation_id: contact_ref.to_owned(),
            message_id,
            timestamp: now_unix_ms(),
            size: text.len(),
        })
    }

    fn opaque_id(prefix: &str) -> String {
        use rand::RngCore;
        let mut bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut bytes);
        format!("{prefix}-{}", hex::encode(bytes))
    }
}

#[async_trait]
impl EventSource for WhatsAppChannel {
    fn id(&self) -> &str {
        "whatsapp"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        // WhatsApp inbound is consumed by the shared private Unix webhook
        // ingress, not this channel's outbound transport pump. Keep this source
        // pending so the channel never fabricates events or opens a listener.
        std::future::pending().await
    }

    async fn shutdown(&self) {
        WhatsAppChannel::shutdown(self).await;
    }
}

#[async_trait]
impl ChannelSender for WhatsAppChannel {
    async fn send_text(
        &self,
        _conversation_id: &str,
        _text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        // A direct send is refused. Every WhatsApp send must be prepared and
        // then confirmed with a single-use code, so the daemon's generic
        // direct-send path never reaches this transport. This is the
        // adapter-level guarantee: even a caller that bypassed the daemon's
        // approval check could not reach the provider from here.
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
            "WhatsApp file sends are not approved or implemented".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "WhatsApp attachment downloads are not approved or implemented".into(),
        ))
    }
}

#[async_trait]
impl SendApprovalChannel for WhatsAppChannel {
    async fn prepare_send(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
    ) -> EmoResult<SendPreview> {
        // The opaque contact reference is resolved to the canonical phone
        // destination NOW, at preparation time. The approval binds that
        // canonical destination, so a later send cannot be re-pointed at a
        // different contact even if the reference changes meaning.
        let destination = self.resolve_contact(conversation_id)?;
        if !self.send_authorized || !self.allows_destination(&destination) {
            return Err(EmoError::Channel(
                "WhatsApp send is not explicitly authorized for this recipient".into(),
            ));
        }
        let value = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("WhatsApp text must be UTF-8".into()))?;
        if value.is_empty()
            || value.len() > MAX_TEXT_BYTES
            || value.chars().count() > MAX_TEXT_CHARS
        {
            return Err(EmoError::InvalidInput(format!(
                "WhatsApp text must contain 1..={MAX_TEXT_CHARS} characters and at most {MAX_TEXT_BYTES} UTF-8 bytes"
            )));
        }
        let id = WhatsAppChannel::opaque_id("approval");
        let code = WhatsAppChannel::opaque_id("confirm");
        let body_hash = hash_bytes(text.as_bytes());
        let expires_at = Instant::now() + APPROVAL_TTL;
        let mut approvals = self.approvals.lock().unwrap();
        approvals.retain(|approval| approval.expires_at > Instant::now());
        if approvals.len() >= APPROVAL_CAPACITY {
            return Err(EmoError::Unavailable);
        }
        approvals.push(PendingApproval {
            id: id.clone(),
            code: Zeroizing::new(code.clone()),
            destination: destination.clone(),
            body_hash: body_hash.clone(),
            expires_at,
        });
        Ok(SendPreview {
            channel: self.id().into(),
            // The preview names the contact by its opaque reference, never by
            // the canonical phone number. The owner confirms a person.
            conversation_id: conversation_id.to_owned(),
            // The preview shows the contact reference, never the phone number.
            // The owner confirms a person, not a raw target.
            target_display: conversation_id.to_owned(),
            body_size: text.len(),
            body_hash,
            approval_id: id,
            confirmation_code: emo_core::SecretString::from_text(&code),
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
        let destination = self.resolve_contact(conversation_id)?;
        let approvals = self.approvals.lock().unwrap();
        let approval = approvals
            .iter()
            .find(|approval| approval.id == approval_id)
            .ok_or(EmoError::InvalidSendConfirmation)?;
        if approval.expires_at <= Instant::now()
            || approval.destination != destination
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
        let destination = {
            let mut approvals = self.approvals.lock().unwrap();
            let index = approvals
                .iter()
                .position(|approval| approval.id == approval_id)
                .ok_or(EmoError::InvalidSendConfirmation)?;
            let approval = &approvals[index];
            if approval.expires_at <= Instant::now()
                || approval.destination != self.resolve_contact(conversation_id)?
                || approval.body_hash != hash_bytes(text.as_bytes())
                || approval.code.as_str() != confirmation_code
            {
                return Err(EmoError::InvalidSendConfirmation);
            }
            let destination = approval.destination.clone();
            // Consume the approval before any network I/O. A replay finds no
            // approval and cannot send.
            approvals.remove(index);
            destination
        };
        admit()?;
        self.send_confirmed_internal(&destination, conversation_id, text)
            .await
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

#[async_trait]
impl Channel for WhatsAppChannel {
    async fn connect(&self) -> EmoResult<()> {
        WhatsAppChannel::connect(self).await
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "WhatsApp Cloud".into(),
            connected: self.connected.load(Ordering::SeqCst),
            // WhatsApp Cloud outbound rejects are destination-scoped; inbound
            // readiness is reported by the webhook connection diagnostics.
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            // WhatsApp Cloud reports no operational readiness marker. ADR 0022
            // states that configuration readiness is local only, and live
            // token validity, business verification and template approval
            // stay unverified, so the marker stays unset.
            readiness: None,
        }
    }

    fn send_approval(&self) -> Option<&dyn SendApprovalChannel> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::config::DEFAULT_GRAPH_VERSION;
    use crate::transport::TransportError;

    #[derive(Default)]
    struct RecordingTransport {
        sends: Mutex<Vec<(String, String, String, String)>>,
    }

    #[async_trait]
    impl WhatsAppTransport for RecordingTransport {
        async fn send_text(
            &self,
            phone_number_id: &str,
            graph_version: &str,
            to: &str,
            text: &str,
        ) -> Result<String, TransportError> {
            self.sends.lock().unwrap().push((
                phone_number_id.to_owned(),
                graph_version.to_owned(),
                to.to_owned(),
                text.to_owned(),
            ));
            Ok("wamid.SYNTHETIC_CHANNEL_ID".to_owned())
        }
    }

    fn channel() -> (Arc<WhatsAppChannel>, Arc<RecordingTransport>) {
        let transport = Arc::new(RecordingTransport::default());
        let channel = WhatsAppChannel::with_transport(
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".to_owned()],
                true,
            ),
            transport.clone(),
        )
        .unwrap();
        (channel, transport)
    }

    fn channel_with_contacts() -> (
        Arc<WhatsAppChannel>,
        Arc<RecordingTransport>,
        Arc<ContactRegistry>,
    ) {
        let transport = Arc::new(RecordingTransport::default());
        let contacts = Arc::new(ContactRegistry::new());
        let channel = WhatsAppChannel::with_contacts(
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".to_owned()],
                true,
            ),
            transport.clone(),
            contacts.clone(),
            "wa-main".to_owned(),
        )
        .unwrap();
        (channel, transport, contacts)
    }

    #[tokio::test]
    async fn a_direct_send_is_refused_and_the_transport_is_never_reached() {
        let (channel, transport) = channel();
        assert!(!channel.info().connected);
        channel.connect().await.unwrap();
        assert!(channel.info().connected);
        assert!(channel.info().can_send_text);
        assert!(!channel.info().can_send_file);
        assert!(!channel.info().can_download);

        // The adapter itself refuses a direct send. Every WhatsApp send must
        // be prepared and then confirmed with a single-use code.
        let error = channel
            .send_text(
                "phone:8613812345678",
                &SecretBytes::from_text("synthetic fixture body"),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::SendConfirmationRequired));
        assert!(transport.sends.lock().unwrap().is_empty());
        channel.shutdown().await;
        assert!(!channel.info().connected);
    }

    #[tokio::test]
    async fn a_confirmed_send_uses_the_authorized_transport_boundary() {
        let (channel, transport, contacts) = channel_with_contacts();
        learn_contact(&contacts, "106540352242922");
        let body = SecretBytes::from_text("synthetic fixture body");
        let preview = channel.prepare_send(CONTACT_REF, &body).await.unwrap();
        let code = preview.confirmation_code.as_str().to_owned();
        let sent = channel
            .send_text_confirmed(CONTACT_REF, &body, &preview.approval_id, &code)
            .await
            .unwrap();
        assert_eq!(sent.channel, "whatsapp");
        // The sent reference names the contact by its opaque reference. The
        // canonical phone number never leaves the adapter.
        assert_eq!(sent.conversation_id, CONTACT_REF);
        assert_eq!(sent.message_id, "wamid.SYNTHETIC_CHANNEL_ID");
        assert_eq!(sent.size, "synthetic fixture body".len());
        {
            let sends = transport.sends.lock().unwrap();
            assert_eq!(sends.len(), 1);
            assert_eq!(sends[0].0, "106540352242922");
            assert_eq!(sends[0].1, DEFAULT_GRAPH_VERSION);
            assert_eq!(sends[0].2, "8613812345678");
            assert_eq!(sends[0].3, "synthetic fixture body");
        }
    }

    #[tokio::test]
    async fn invalid_or_unapproved_sends_never_reach_the_transport() {
        let (channel, transport) = channel();
        for destination in [
            "8613812345678",
            "phone:+8613812345678",
            "user:8613812345678",
        ] {
            assert!(
                channel
                    .send_text(
                        destination,
                        &SecretBytes::from_text("synthetic fixture body"),
                        None,
                    )
                    .await
                    .is_err()
            );
        }
        assert!(
            channel
                .send_text(
                    "phone:8613812345678",
                    &SecretBytes::from_text("synthetic fixture body"),
                    Some("wamid.SYNTHETIC_INBOUND_ID"),
                )
                .await
                .is_err()
        );
        assert!(
            channel
                .send_text("phone:8613812345678", &SecretBytes::from_text(""), None)
                .await
                .is_err()
        );
        assert!(
            channel
                .send_file(
                    "phone:8613812345678",
                    "synthetic.txt",
                    &SecretBytes::from_text("synthetic fixture body"),
                    None,
                )
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unallowlisted_contact_is_never_sendable() {
        let transport = Arc::new(RecordingTransport::default());
        let contacts = Arc::new(ContactRegistry::new());
        let channel = WhatsAppChannel::with_contacts(
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613800000000".to_owned()],
                true,
            ),
            transport.clone(),
            contacts.clone(),
            "wa-main".to_owned(),
        )
        .unwrap();
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                CONTACT_REF,
                "phone:8613812345679",
                now_unix_ms(),
            )
            .unwrap();
        let error = channel
            .prepare_send(
                CONTACT_REF,
                &SecretBytes::from_text("synthetic fixture body"),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::Channel(_)));
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn non_sent_provider_outcomes_never_produce_a_sent_reference() {
        struct FailedTransport(TransportError);

        #[async_trait]
        impl WhatsAppTransport for FailedTransport {
            async fn send_text(
                &self,
                _phone_number_id: &str,
                _graph_version: &str,
                _to: &str,
                _text: &str,
            ) -> Result<String, TransportError> {
                Err(self.0.clone())
            }
        }

        for outcome in [
            TransportError::NotAccepted,
            TransportError::Unconfirmed,
            TransportError::RecipientMismatch,
            TransportError::Malformed,
            TransportError::Network,
            TransportError::ResponseTooLarge,
        ] {
            let contacts = Arc::new(ContactRegistry::new());
            let channel = WhatsAppChannel::with_contacts(
                WhatsAppConfig::new(
                    "synthetic-token-canary",
                    "106540352242922",
                    DEFAULT_GRAPH_VERSION,
                    vec!["phone:8613812345678".to_owned()],
                    true,
                ),
                Arc::new(FailedTransport(outcome.clone())),
                contacts.clone(),
                "wa-main".to_owned(),
            )
            .unwrap();
            contacts
                .remember(
                    "wa-main",
                    "106540352242922",
                    CONTACT_REF,
                    "phone:8613812345678",
                    now_unix_ms(),
                )
                .unwrap();
            let body = SecretBytes::from_text("synthetic fixture body");
            let preview = channel.prepare_send(CONTACT_REF, &body).await.unwrap();
            let code = preview.confirmation_code.as_str().to_owned();
            let error = channel
                .send_text_confirmed(CONTACT_REF, &body, &preview.approval_id, &code)
                .await
                .unwrap_err();
            if matches!(
                outcome,
                TransportError::Network
                    | TransportError::ResponseTooLarge
                    | TransportError::Unconfirmed
            ) {
                assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
            } else {
                assert!(matches!(error, EmoError::Channel(_)));
            }
        }
    }

    #[tokio::test]
    async fn receive_is_pending_and_never_fabricates_an_event() {
        let (channel, transport) = channel();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), channel.next_event())
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    // --- Per-contact identity and single-use approval ---

    const CONTACT_REF: &str = "opaque_contact_canary";

    fn learn_contact(contacts: &ContactRegistry, number_id: &str) {
        contacts
            .remember(
                "wa-main",
                number_id,
                CONTACT_REF,
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn a_contact_reference_resolves_to_the_canonical_destination() {
        let (channel, _transport, contacts) = channel_with_contacts();
        learn_contact(&contacts, "106540352242922");
        let preview = channel
            .prepare_send(
                CONTACT_REF,
                &SecretBytes::from_text("synthetic fixture body"),
            )
            .await
            .unwrap();
        // The approval binds the canonical destination internally, but neither
        // the preview's conversation id nor its target display carries the
        // phone number: both name the contact by its opaque reference.
        assert_eq!(preview.conversation_id, CONTACT_REF);
        assert_eq!(preview.target_display, CONTACT_REF);
        assert!(!preview.target_display.contains("8613812345678"));
        assert_eq!(preview.channel, "whatsapp");
    }

    #[tokio::test]
    async fn an_unknown_contact_reference_is_never_sendable() {
        let (channel, transport, _contacts) = channel_with_contacts();
        let error = channel
            .prepare_send(
                CONTACT_REF,
                &SecretBytes::from_text("synthetic fixture body"),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::Channel(_)));
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_contact_learned_on_another_phone_number_never_resolves() {
        let (channel, transport, contacts) = channel_with_contacts();
        // The contact wrote to a different business number.
        learn_contact(&contacts, "999999999");
        assert!(
            channel
                .prepare_send(
                    CONTACT_REF,
                    &SecretBytes::from_text("synthetic fixture body")
                )
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_closed_customer_service_window_fails_closed_with_a_clear_message() {
        let (channel, transport, contacts) = channel_with_contacts();
        // The contact wrote more than 24 hours ago.
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                CONTACT_REF,
                "phone:8613812345678",
                now_unix_ms() - 24 * 60 * 60 * 1_000 - 1_000,
            )
            .unwrap();
        let error = channel
            .prepare_send(
                CONTACT_REF,
                &SecretBytes::from_text("synthetic fixture body"),
            )
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("customer-service window"), "{message}");
        assert!(message.contains("template"), "{message}");
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_prepared_send_requires_a_single_use_confirmation() {
        let (channel, transport, contacts) = channel_with_contacts();
        learn_contact(&contacts, "106540352242922");
        let body = SecretBytes::from_text("synthetic fixture body");
        let preview = channel.prepare_send(CONTACT_REF, &body).await.unwrap();
        let code = preview.confirmation_code.as_str().to_owned();
        // A wrong code never reaches the transport.
        assert!(
            channel
                .send_text_confirmed(CONTACT_REF, &body, &preview.approval_id, "wrong-code")
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
        // A different body never reaches the transport.
        assert!(
            channel
                .send_text_confirmed(
                    CONTACT_REF,
                    &SecretBytes::from_text("different body"),
                    &preview.approval_id,
                    &code
                )
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
        // A different contact never reaches the transport. The approval is
        // bound to the canonical destination, so a different person cannot
        // borrow the first person's approval even with the right code.
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                "opaque_contact_other",
                "phone:8613800000000",
                now_unix_ms(),
            )
            .unwrap();
        assert!(
            channel
                .send_text_confirmed("opaque_contact_other", &body, &preview.approval_id, &code)
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
        // The correct confirmation sends once.
        let sent = channel
            .send_text_confirmed(CONTACT_REF, &body, &preview.approval_id, &code)
            .await
            .unwrap();
        assert_eq!(sent.conversation_id, CONTACT_REF);
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
        // A replay of the same approval cannot send again.
        assert!(
            channel
                .send_text_confirmed(CONTACT_REF, &body, &preview.approval_id, &code)
                .await
                .is_err()
        );
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_expired_approval_never_sends() {
        let (channel, transport, contacts) = channel_with_contacts();
        learn_contact(&contacts, "106540352242922");
        let body = SecretBytes::from_text("synthetic fixture body");
        let preview = channel.prepare_send(CONTACT_REF, &body).await.unwrap();
        let code = preview.confirmation_code.as_str().to_owned();
        // Force the approval to expire.
        {
            let mut approvals = channel.approvals.lock().unwrap();
            for approval in approvals.iter_mut() {
                approval.expires_at = Instant::now() - Duration::from_secs(1);
            }
        }
        assert!(
            channel
                .send_text_confirmed(CONTACT_REF, &body, &preview.approval_id, &code)
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unallowlisted_contact_is_never_preparable() {
        let transport = Arc::new(RecordingTransport::default());
        let contacts = Arc::new(ContactRegistry::new());
        let channel = WhatsAppChannel::with_contacts(
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613800000000".to_owned()],
                true,
            ),
            transport.clone(),
            contacts.clone(),
            "wa-main".to_owned(),
        )
        .unwrap();
        contacts
            .remember(
                "wa-main",
                "106540352242922",
                CONTACT_REF,
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
        assert!(
            channel
                .prepare_send(
                    CONTACT_REF,
                    &SecretBytes::from_text("synthetic fixture body")
                )
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
    }
}
