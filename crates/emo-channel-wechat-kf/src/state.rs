//! The shared, in-memory state of the WeChat Customer Service channel.
//!
//! The channel adapter and the callback adapter are two halves of one
//! official contract: the callback tells the daemon that a customer-service
//! account has new traffic, and the adapter then pulls the actual messages
//! with the official `kf/sync_msg` endpoint.
//!
//! Both halves share this state, because the per-person mapping must be the
//! same object whether a message arrives through the pull or a send is
//! prepared. The state lives in daemon memory only. It holds opaque per-person
//! refs, the canonical platform identifiers they map to, the pull cursor, and
//! the official per-session allowance. It is never written to disk.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::Mutex as AsyncMutex;

use emo_core::{EmoError, EmoResult, SecretBytes};
use emo_webhook::{ContentScope, WebhookCapability, WebhookEnvelope, WebhookEvent, opaque_ref};

use crate::identity::{PersonRegistry, SendRefusal};
use crate::transport::SyncedMessage;

/// The channel id. It is distinct from the personal-WeChat `wechat` channel
/// and from the WeCom `wecom` channel.
pub const CHANNEL_ID: &str = "wechat-kf";
/// The display name.
pub const DISPLAY_NAME: &str = "微信客服";

/// The shared state of one WeChat Customer Service connection.
pub struct KfState {
    /// The in-memory person registry.
    people: Mutex<PersonRegistry>,
    /// The secret that derives every opaque reference of this connection.
    /// It is never persisted and never leaves the daemon process.
    secret: Vec<u8>,
    /// The pull cursor of each customer-service account.
    ///
    /// The official `sync_msg` endpoint is incremental: the cursor names the
    /// position the next pull continues from. The cursor is metadata only and
    /// lives in memory.
    cursors: Mutex<HashMap<String, String>>,
    /// One pull lock per customer-service account.
    ///
    /// The official `sync_msg` endpoint is incremental, and the cursor is the
    /// only record of where the next pull continues from. Two concurrent
    /// pulls of the same account would both read the same cursor and both
    /// advance it, so the same batch of messages could be consumed twice —
    /// and each message consumes the official per-session allowance, so a
    /// duplicate consumption would also spend the customer's allowance
    /// twice.
    ///
    /// The lock is **per `open_kfid`**, not per connection: different
    /// customer-service accounts pull independently and must not block one
    /// another.
    pull_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl KfState {
    pub fn new(secret: Vec<u8>, connection_id: &str) -> Arc<Self> {
        Arc::new(Self {
            people: Mutex::new(PersonRegistry::new(secret.clone(), connection_id)),
            secret,
            cursors: Mutex::new(HashMap::new()),
            pull_locks: Mutex::new(HashMap::new()),
        })
    }

    /// The pull lock of one customer-service account.
    ///
    /// The lock is created on first use and then kept, so two callers that
    /// pull the same account always serialise on the *same* lock.
    pub fn pull_lock(&self, open_kfid: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.pull_locks.lock().unwrap();
        locks
            .entry(open_kfid.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// The pull cursor of one customer-service account.
    pub fn cursor(&self, open_kfid: &str) -> Option<String> {
        self.cursors.lock().unwrap().get(open_kfid).cloned()
    }

    /// Record the pull cursor of one customer-service account.
    pub fn set_cursor(&self, open_kfid: &str, cursor: &str) {
        if cursor.is_empty() {
            return;
        }
        self.cursors
            .lock()
            .unwrap()
            .insert(open_kfid.to_owned(), cursor.to_owned());
    }

    /// Resolve one opaque person ref into the canonical platform identifiers.
    ///
    /// This is internal to the adapter. It is never exposed through IPC,
    /// MCP, or the CLI.
    pub fn resolve_person(&self, person_ref: &str) -> Option<(String, String)> {
        let people = self.people.lock().unwrap();
        people
            .resolve(person_ref)
            .map(|(open_kfid, external_userid)| (open_kfid.to_owned(), external_userid.to_owned()))
    }

    /// The opaque ref of one customer, if that customer is known.
    pub fn person_for_external(&self, open_kfid: &str, external_userid: &str) -> Option<String> {
        let people = self.people.lock().unwrap();
        if !people.is_known(open_kfid, external_userid) {
            return None;
        }
        Some(people.person_ref(open_kfid, external_userid))
    }

    /// Turn one official `sync_msg` entry into a verified inbound event.
    ///
    /// Returns `None` for an entry this slice does not forward: a non-text
    /// message, or a message that is not from the customer. Non-text entries
    /// are metadata only and are never downloaded, decoded, or stored.
    ///
    /// A customer write reopens the official window and restores the official
    /// allowance for that session, exactly as the official rule states.
    ///
    /// `connection_id` is the webhook connection the event belongs to. The
    /// private ingress routes by it, so it comes from the profile rather than
    /// from the shared state.
    pub fn to_event(&self, message: &SyncedMessage, connection_id: &str) -> Option<WebhookEvent> {
        if !message.is_from_customer() {
            return None;
        }
        let text = message.text.clone()?;
        if text.is_empty() || text.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES {
            return None;
        }
        let now_ms = emo_core::now_unix_ms();
        // The official `send_time` is the anchor of the 48-hour window. An
        // unusable timestamp is passed on as zero, which opens no window
        // rather than substituting the processing instant — substituting it
        // would treat a possibly very old message as a fresh one and fail
        // open on a platform hard limit.
        let write_ms = if message.send_time > 0 {
            message.send_time.saturating_mul(1_000)
        } else {
            0
        };
        let person_ref = self.people.lock().unwrap().record_customer_write(
            &message.open_kfid,
            &message.external_userid,
            now_ms,
            write_ms,
        );
        let occurred_at = if write_ms > 0 { write_ms } else { now_ms };
        Some(WebhookEvent {
            envelope: WebhookEnvelope {
                channel: CHANNEL_ID.into(),
                connection_id: connection_id.to_owned(),
                event_id: opaque_ref(&self.secret, "event", &message.msgid),
                event_type: "message.received".into(),
                occurred_at,
                received_at: now_ms,
                // The per-person ref is the identity the AI addresses. The raw
                // `external_userid` never enters an envelope.
                sender_ref: Some(person_ref.clone()),
                conversation_ref: Some(person_ref),
                message_ref: Some(opaque_ref(&self.secret, "message", &message.msgid)),
                content_scope: ContentScope::MemoryOnly,
                capabilities: vec![WebhookCapability::InboundEvent],
            },
            body: SecretBytes::from_text(text),
        })
    }

    /// Count one message the customer can see against the official
    /// allowance.
    pub fn record_sent(&self, person_ref: &str) {
        self.people
            .lock()
            .unwrap()
            .record_sent(person_ref, emo_core::now_unix_ms());
    }

    /// Check the official window and allowance without consuming anything.
    pub fn check_send(&self, person_ref: &str) -> Result<(), SendRefusal> {
        let people = self.people.lock().unwrap();
        people.check_send(person_ref, emo_core::now_unix_ms())
    }

    /// The number of messages the customer can already see in this window.
    pub fn sent_count(&self, person_ref: &str) -> Option<usize> {
        let people = self.people.lock().unwrap();
        people.sent_count(person_ref)
    }

    /// Forget every person whose official window has closed.
    pub fn expire(&self) {
        self.people.lock().unwrap().expire(emo_core::now_unix_ms());
    }

    /// The number of tracked people. Used by diagnostics and tests.
    pub fn tracked_people(&self) -> usize {
        self.people.lock().unwrap().tracked_people()
    }
}

/// Validate one destination and return the opaque person ref.
///
/// The destination must be the opaque ref of a known person. A raw platform
/// identifier is never a valid destination: the AI only ever sees the opaque
/// ref.
pub fn resolve_destination(state: &KfState, conversation_id: &str) -> EmoResult<String> {
    if conversation_id.is_empty() || conversation_id.len() > emo_core::MAX_IDENTIFIER_BYTES {
        return Err(EmoError::NotPermitted);
    }
    if !conversation_id.starts_with(crate::identity::PERSON_REF_PREFIX) {
        return Err(EmoError::NotPermitted);
    }
    if state.resolve_person(conversation_id).is_none() {
        return Err(EmoError::NotFound);
    }
    Ok(conversation_id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SyncedMessage;

    fn state() -> Arc<KfState> {
        KfState::new(b"synthetic-secret".to_vec(), "kf-main")
    }

    fn customer_message(external_userid: &str, body: &str) -> SyncedMessage {
        SyncedMessage {
            msgid: format!("msg-{external_userid}"),
            open_kfid: "wk1".into(),
            external_userid: external_userid.into(),
            send_time: emo_core::now_unix_ms() / 1_000,
            origin: 3,
            servicer_userid: None,
            msgtype: "text".into(),
            text: Some(body.into()),
        }
    }

    #[test]
    fn a_customer_message_becomes_an_event_addressed_by_the_person_ref() {
        let state = state();
        let event = state
            .to_event(&customer_message("wm1", "hello"), "kf-main")
            .unwrap();
        let person_ref = event.envelope.sender_ref.clone().unwrap();
        assert_eq!(event.envelope.conversation_ref.as_ref(), Some(&person_ref));
        assert!(person_ref.starts_with(crate::identity::PERSON_REF_PREFIX));
        assert!(event.envelope.validate().is_ok());
        assert_eq!(event.body.as_bytes(), b"hello");
        // The raw platform identifier never enters the envelope.
        assert!(!format!("{:?}", event.envelope).contains("wm1"));
    }

    #[test]
    fn the_event_carries_the_connection_the_ingress_routes_by() {
        let state = state();
        let event = state
            .to_event(&customer_message("wm1", "hello"), "kf-second")
            .unwrap();
        assert_eq!(event.envelope.connection_id, "kf-second");
        assert!(event.envelope.validate().is_ok());
    }

    #[test]
    fn two_people_get_two_different_conversations() {
        let state = state();
        let first = state
            .to_event(&customer_message("wm1", "hello"), "kf-main")
            .unwrap();
        let second = state
            .to_event(&customer_message("wm2", "hello"), "kf-main")
            .unwrap();
        assert_ne!(
            first.envelope.conversation_ref,
            second.envelope.conversation_ref
        );
    }

    #[test]
    fn a_human_agent_message_is_not_forwarded() {
        let state = state();
        let mut message = customer_message("wm1", "hello");
        message.origin = 5;
        assert!(state.to_event(&message, "kf-main").is_none());
    }

    #[test]
    fn a_non_text_message_carries_no_body() {
        let state = state();
        let mut message = customer_message("wm1", "hello");
        message.msgtype = "image".into();
        message.text = None;
        assert!(state.to_event(&message, "kf-main").is_none());
    }

    #[test]
    fn an_unknown_destination_is_refused() {
        let state = state();
        assert!(matches!(
            resolve_destination(&state, "wm1"),
            Err(EmoError::NotPermitted)
        ));
        assert!(matches!(
            resolve_destination(
                &state,
                "opaque_0000000000000000000000000000000000000000000000000000000000000000"
            ),
            Err(EmoError::NotFound)
        ));
    }

    #[test]
    fn a_known_destination_resolves_to_its_ref() {
        let state = state();
        let event = state
            .to_event(&customer_message("wm1", "hello"), "kf-main")
            .unwrap();
        let person_ref = event.envelope.sender_ref.clone().unwrap();
        assert_eq!(
            resolve_destination(&state, &person_ref).ok(),
            Some(person_ref.clone())
        );
    }
}
