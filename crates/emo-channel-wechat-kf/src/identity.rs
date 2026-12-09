//! Per-person identity and the official customer-service send allowance.
//!
//! WeChat Customer Service identifies every customer with an
//! `external_userid`. emo never exposes that value to the AI or to a
//! Harness: the AI addresses a person by an opaque per-person ref. The
//! mapping from ref to the canonical `external_userid` lives in daemon
//! memory only, is bounded, and expires with the official 48-hour window.
//!
//! The official allowance is: "within 48 hours of the customer last writing,
//! at most 5 messages". The count is per `(open_kfid, external_userid)`
//! session and covers every message the customer can see: the AI's own
//! sends, human agents' sends in the WeCom client, and messages sent through
//! the send API (which `sync_msg` does not return). emo therefore counts
//! conservatively and refuses a send when the window is closed or the
//! allowance is exhausted.
//!
//! The window is measured from the official `send_time` of the customer's
//! last message, not from the moment emo processed it, so a delayed pull can
//! never extend a customer's reply window.

use std::collections::{HashMap, VecDeque};

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// The official window after the customer's last message, in milliseconds.
pub const CUSTOMER_WINDOW_MS: i64 = 48 * 60 * 60 * 1_000;
/// The official per-session message allowance.
pub const CUSTOMER_MESSAGE_QUOTA: usize = 5;

/// Upper bound on tracked people. The mapping is in-memory and bounded.
pub const MAX_TRACKED_PEOPLE: usize = 4_096;

/// The prefix of an opaque per-person ref.
///
/// The shape matches `emo-webhook`'s opaque reference: `opaque_` followed by
/// 64 hexadecimal characters. A person ref can therefore be used directly as
/// an envelope reference without a second derivation.
pub const PERSON_REF_PREFIX: &str = "opaque_";

/// Why a send is refused. The reason carries no customer value, no body, and
/// no platform identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendRefusal {
    /// No customer in this session has written within the official window.
    WindowClosed,
    /// The official per-session allowance is exhausted.
    QuotaExhausted,
    /// The destination is not a known person.
    UnknownPerson,
}

impl SendRefusal {
    /// A stable, value-free reason code for diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::WindowClosed => "customer_window_closed",
            Self::QuotaExhausted => "customer_quota_exhausted",
            Self::UnknownPerson => "unknown_customer",
        }
    }

    /// A stable, value-free human message.
    pub fn message(self) -> &'static str {
        match self {
            Self::WindowClosed => "the customer has not written within the 48-hour official window",
            Self::QuotaExhausted => {
                "the official 5-message allowance for this customer session is exhausted"
            }
            Self::UnknownPerson => "no known customer for this destination",
        }
    }
}

/// One tracked customer session.
///
/// `last_customer_write_ms` is the official moment the customer last wrote,
/// and `sent` is the number of messages the customer can already see since
/// that write.
struct PersonState {
    /// The official `send_time` of the customer's last message, in
    /// milliseconds. The official window is measured from this instant.
    last_customer_write_ms: Option<i64>,
    /// Messages the customer can already see in the current window.
    ///
    /// The official rule counts every message in the session, including human
    /// agents' sends in the WeCom client and messages sent through the send
    /// API. `sync_msg` returns the human agents' sends (`origin = 5`), so
    /// those are counted here; the API's own sends are counted locally when
    /// they succeed.
    sent: usize,
    /// When this entry was last touched, for bounded eviction.
    touched_ms: i64,
}

/// The in-memory map from an opaque per-person ref to the canonical
/// `external_userid`.
///
/// The ref is an HMAC over the `(connection, open_kfid, external_userid)`
/// triple, so:
/// - the same person writing again produces the same ref;
/// - two different people produce different refs;
/// - the same person under a different customer-service account is a
///   different ref, so two accounts never share an identity;
/// - the same person on a different connection is a different ref, so two
///   connections never share an identity;
/// - the ref is stable across reconnects and process restarts, because it is
///   derived from the platform identifier and the configured account rather
///   than from process state;
/// - the raw `external_userid` never leaves this module.
pub struct PersonRegistry {
    /// The secret used to derive opaque refs. It is never persisted.
    secret: Vec<u8>,
    /// The connection this registry serves. It scopes every ref.
    connection_id: String,
    /// `(open_kfid, external_userid)` -> state.
    states: HashMap<(String, String), PersonState>,
    /// Ref -> `(open_kfid, external_userid)`.
    refs: HashMap<String, (String, String)>,
    /// Insertion order, for bounded eviction.
    order: VecDeque<(String, String)>,
}

impl PersonRegistry {
    pub fn new(secret: Vec<u8>, connection_id: &str) -> Self {
        Self {
            secret,
            connection_id: connection_id.to_owned(),
            states: HashMap::new(),
            refs: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// The connection this registry serves.
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    /// Derive the opaque per-person ref for one customer.
    ///
    /// The ref is bound to the connection and to the customer-service
    /// account, so the same platform identifier in another account or on
    /// another connection is a different person.
    pub fn person_ref(&self, open_kfid: &str, external_userid: &str) -> String {
        let mut mac =
            HmacSha256::new_from_slice(&self.secret).expect("HMAC accepts every key length");
        mac.update(b"emo-wechat-kf-person-v1");
        mac.update(&[0]);
        mac.update(self.connection_id.as_bytes());
        mac.update(&[0]);
        mac.update(open_kfid.as_bytes());
        mac.update(&[0]);
        mac.update(external_userid.as_bytes());
        format!(
            "{PERSON_REF_PREFIX}{}",
            hex::encode(mac.finalize().into_bytes())
        )
    }

    /// Record that a customer wrote, and return their opaque ref.
    ///
    /// A customer write reopens the official window and restores the
    /// allowance, exactly as the official rule states ("if the user keeps
    /// writing, the enterprise can send again").
    ///
    /// `write_ms` is the official `send_time` of that message. It is the
    /// instant the official window is measured from.
    pub fn record_customer_write(
        &mut self,
        open_kfid: &str,
        external_userid: &str,
        now_ms: i64,
        write_ms: i64,
    ) -> String {
        let key = (open_kfid.to_owned(), external_userid.to_owned());
        let ref_value = self.person_ref(open_kfid, external_userid);
        let entry = self
            .states
            .entry(key.clone())
            .or_insert_with(|| PersonState {
                last_customer_write_ms: None,
                sent: 0,
                touched_ms: now_ms,
            });
        // A message whose official timestamp is unusable cannot be trusted to
        // open a window. The two fallbacks are mutually exclusive:
        //
        // - a usable platform timestamp opens the window, measured from that
        //   timestamp;
        // - an unusable one opens **no** window.
        //
        // Substituting the processing instant for an unusable timestamp would
        // treat a possibly very old message as a fresh one, which is a
        // fail-*open* direction on a platform hard limit. Closing the window
        // is the fail-closed direction.
        //
        // The allowance is still reset either way: the customer demonstrably
        // wrote, which is a fact independent of the timestamp.
        entry.last_customer_write_ms = (write_ms > 0).then_some(write_ms);
        entry.sent = 0;
        entry.touched_ms = now_ms;
        if !self.refs.contains_key(&ref_value) {
            self.refs.insert(ref_value.clone(), key.clone());
            self.order.push_back(key.clone());
            while self.order.len() > MAX_TRACKED_PEOPLE {
                if let Some(old) = self.order.pop_front() {
                    self.states.remove(&old);
                    self.refs.retain(|_, value| *value != old);
                }
            }
        }
        ref_value
    }

    /// Resolve an opaque ref back to the canonical platform identifiers.
    pub fn resolve(&self, person_ref: &str) -> Option<(&str, &str)> {
        self.refs
            .get(person_ref)
            .map(|(open_kfid, external_userid)| (open_kfid.as_str(), external_userid.as_str()))
    }

    /// Whether one customer is tracked.
    pub fn is_known(&self, open_kfid: &str, external_userid: &str) -> bool {
        self.states
            .contains_key(&(open_kfid.to_owned(), external_userid.to_owned()))
    }

    /// Check whether a send is allowed right now, without consuming the
    /// allowance.
    ///
    /// The check is fail-closed: an unknown person, a closed window, or an
    /// exhausted allowance all refuse the send.
    pub fn check_send(&self, person_ref: &str, now_ms: i64) -> Result<(), SendRefusal> {
        let Some((open_kfid, external_userid)) = self.refs.get(person_ref) else {
            return Err(SendRefusal::UnknownPerson);
        };
        let Some(state) = self
            .states
            .get(&(open_kfid.clone(), external_userid.clone()))
        else {
            return Err(SendRefusal::UnknownPerson);
        };
        let Some(last_write) = state.last_customer_write_ms else {
            return Err(SendRefusal::WindowClosed);
        };
        // A last write in the future is not a usable anchor: the platform
        // timestamp is untrustworthy, so the window is treated as closed.
        // Computing `now - last_write` first would yield a negative number,
        // and a negative number is *not* greater than the window — it would
        // read as "the window is still open". That is a fail-open direction on
        // a platform hard limit, so the direction is checked explicitly.
        if last_write > now_ms {
            return Err(SendRefusal::WindowClosed);
        }
        if now_ms.saturating_sub(last_write) > CUSTOMER_WINDOW_MS {
            return Err(SendRefusal::WindowClosed);
        }
        if state.sent >= CUSTOMER_MESSAGE_QUOTA {
            return Err(SendRefusal::QuotaExhausted);
        }
        Ok(())
    }

    /// Count one message the customer can see, so the next check sees the
    /// reduced allowance.
    ///
    /// This is called for every message the customer can see in the session:
    /// a human agent's send observed through `sync_msg` (`origin = 5`) and
    /// emo's own successful API send.
    pub fn record_sent(&mut self, person_ref: &str, now_ms: i64) {
        let Some((open_kfid, external_userid)) = self.refs.get(person_ref).cloned() else {
            return;
        };
        if let Some(state) = self.states.get_mut(&(open_kfid, external_userid)) {
            state.sent = state.sent.saturating_add(1);
            state.touched_ms = now_ms;
        }
    }

    /// The number of messages the customer can already see in this window.
    pub fn sent_count(&self, person_ref: &str) -> Option<usize> {
        let (open_kfid, external_userid) = self.refs.get(person_ref)?;
        self.states
            .get(&(open_kfid.clone(), external_userid.clone()))
            .map(|state| state.sent)
    }

    /// Forget every person whose official window has closed.
    ///
    /// The official window bounds how long emo keeps the mapping, and the
    /// eviction keeps the registry bounded without a timer task.
    ///
    /// A person whose window has closed is dropped, and so is a person whose
    /// anchor is untrustworthy — a timestamp in the future. The direction is
    /// the same as the window check: `now - write` is negative for a future
    /// anchor, and a negative value is *not* greater than the window, so it
    /// would otherwise read as "not expired" and keep an untrusted mapping
    /// alive. Such a mapping is dropped instead.
    pub fn expire(&mut self, now_ms: i64) {
        let expired: Vec<(String, String)> = self
            .states
            .iter()
            .filter(|(_, state)| match state.last_customer_write_ms {
                Some(write) => write > now_ms || now_ms.saturating_sub(write) > CUSTOMER_WINDOW_MS,
                None => true,
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.states.remove(&key);
            self.refs.retain(|_, value| *value != key);
            self.order.retain(|item| *item != key);
        }
    }

    /// The number of tracked people. Used by diagnostics and tests.
    pub fn tracked_people(&self) -> usize {
        self.states.len()
    }
}

/// Derive the registry secret from the configured callback token.
///
/// The secret only has to be stable for one configured connection: it makes
/// the per-person ref unguessable and binds it to that connection. It is
/// never written to disk and never leaves the daemon process.
pub fn registry_secret(callback_token: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(b"emo-wechat-kf-registry-v1");
    hasher.update([0]);
    hasher.update(callback_token);
    hasher.finalize().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000_000;

    fn registry() -> PersonRegistry {
        PersonRegistry::new(b"synthetic-registry-secret".to_vec(), "kf-main")
    }

    #[test]
    fn the_same_person_produces_the_same_ref() {
        let mut registry = registry();
        let first = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        let second = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        assert_eq!(first, second);
    }

    #[test]
    fn two_different_people_produce_different_refs() {
        let mut registry = registry();
        let first = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        let second = registry.record_customer_write("wk1", "wm2", NOW, NOW);
        assert_ne!(first, second);
    }

    #[test]
    fn the_same_platform_identifier_under_another_account_is_another_person() {
        let mut registry = registry();
        let first = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        let other_account = registry.record_customer_write("wk2", "wm1", NOW, NOW);
        assert_ne!(first, other_account);
    }

    #[test]
    fn the_same_platform_identifier_on_another_connection_is_another_person() {
        let mut first = PersonRegistry::new(b"synthetic-registry-secret".to_vec(), "kf-first");
        let mut second = PersonRegistry::new(b"synthetic-registry-secret".to_vec(), "kf-second");
        let one = first.record_customer_write("wk1", "wm1", NOW, NOW);
        let other = second.record_customer_write("wk1", "wm1", NOW, NOW);
        assert_ne!(one, other);
    }

    #[test]
    fn the_ref_survives_a_registry_restart_because_it_is_derived_not_stored() {
        let first = {
            let mut registry = registry();
            registry.record_customer_write("wk1", "wm1", NOW, NOW)
        };
        let second = {
            let mut registry = registry();
            registry.record_customer_write("wk1", "wm1", NOW, NOW)
        };
        assert_eq!(first, second);
    }

    #[test]
    fn the_ref_never_contains_the_raw_platform_identifier() {
        let mut registry = registry();
        let person = registry.record_customer_write("wk1", "wmExternalRaw", NOW, NOW);
        assert!(!person.contains("wmExternalRaw"));
        // The ref has the shape the shared envelope validator accepts.
        assert!(person.starts_with(PERSON_REF_PREFIX));
        assert_eq!(person.len(), PERSON_REF_PREFIX.len() + 64);
        assert!(
            person[PERSON_REF_PREFIX.len()..]
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        );
        // The mapping is in memory only and resolves back to the canonical id.
        assert_eq!(registry.resolve(&person), Some(("wk1", "wmExternalRaw")));
    }

    #[test]
    fn the_window_closes_48_hours_after_the_last_customer_write() {
        let mut registry = registry();
        let person = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        assert!(registry.check_send(&person, NOW).is_ok());
        assert!(
            registry
                .check_send(&person, NOW + CUSTOMER_WINDOW_MS)
                .is_ok()
        );
        assert_eq!(
            registry.check_send(&person, NOW + CUSTOMER_WINDOW_MS + 1),
            Err(SendRefusal::WindowClosed)
        );
    }

    #[test]
    fn the_window_is_measured_from_the_official_send_time_not_the_processing_time() {
        let mut registry = registry();
        // The customer wrote two days ago, but the pull only reached emo now.
        let person =
            registry.record_customer_write("wk1", "wm1", NOW, NOW - CUSTOMER_WINDOW_MS - 1);
        assert_eq!(
            registry.check_send(&person, NOW),
            Err(SendRefusal::WindowClosed)
        );
    }

    #[test]
    fn a_new_customer_write_reopens_the_window_and_the_allowance() {
        let mut registry = registry();
        let person = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        for _ in 0..CUSTOMER_MESSAGE_QUOTA {
            registry.record_sent(&person, NOW);
        }
        assert_eq!(
            registry.check_send(&person, NOW),
            Err(SendRefusal::QuotaExhausted)
        );
        let later = NOW + 60_000;
        registry.record_customer_write("wk1", "wm1", later, later);
        assert!(registry.check_send(&person, later).is_ok());
        assert_eq!(registry.sent_count(&person), Some(0));
    }

    /// A last write in the future must close the window, not open it.
    ///
    /// Computing `now - last_write` first would yield a negative number, and a
    /// negative number is not greater than the window — so the naive check
    /// would read it as "the window is still open".
    #[test]
    fn a_last_write_in_the_future_closes_the_window_instead_of_opening_it() {
        let mut registry = registry();
        let person = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        assert!(registry.check_send(&person, NOW).is_ok());
        // The anchor is moved past "now".
        registry.record_customer_write("wk1", "wm1", NOW, NOW + 60_000);
        assert_eq!(
            registry.check_send(&person, NOW),
            Err(SendRefusal::WindowClosed),
            "a future anchor must not read as an open window"
        );
    }

    /// An unusable platform timestamp must open no window at all.
    ///
    /// Substituting the processing instant for an unusable timestamp would
    /// treat a possibly very old message as a fresh one, which fails open on
    /// the platform's 48-hour hard limit.
    #[test]
    fn an_unusable_timestamp_opens_no_window() {
        let mut registry = registry();
        let person = registry.record_customer_write("wk1", "wm1", NOW, 0);
        assert_eq!(
            registry.check_send(&person, NOW),
            Err(SendRefusal::WindowClosed)
        );
        // The allowance is still reset: the customer demonstrably wrote.
        assert_eq!(registry.sent_count(&person), Some(0));
    }

    /// The window anchor must never overflow into a saturating value.
    ///
    /// `send_time` is in seconds and is multiplied by 1000. A value that
    /// saturates would make `now - last_write` negative and fail open.
    #[test]
    fn a_saturating_timestamp_cannot_open_the_window() {
        let mut registry = registry();
        let saturated = i64::MAX;
        let person = registry.record_customer_write("wk1", "wm1", NOW, saturated);
        assert_eq!(
            registry.check_send(&person, NOW),
            Err(SendRefusal::WindowClosed),
            "a saturated anchor must not read as an open window"
        );
    }

    /// A person whose anchor is untrustworthy must be forgotten.
    ///
    /// `expire` used the same saturating-subtraction expression as the window
    /// check, so a future anchor read as "not expired" and kept an untrusted
    /// mapping alive past the window it belongs to.
    #[test]
    fn a_person_with_a_future_anchor_is_expired() {
        let mut registry = registry();
        let person = registry.record_customer_write("wk1", "wm1", NOW, NOW + 60_000);
        assert!(registry.resolve(&person).is_some());
        registry.expire(NOW);
        assert!(
            registry.resolve(&person).is_none(),
            "a person whose anchor is in the future must be dropped"
        );
    }

    #[test]
    fn the_allowance_is_five_messages_and_then_refuses() {
        let mut registry = registry();
        let person = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        for index in 0..CUSTOMER_MESSAGE_QUOTA {
            assert!(registry.check_send(&person, NOW).is_ok(), "send {index}");
            registry.record_sent(&person, NOW);
        }
        assert_eq!(
            registry.check_send(&person, NOW),
            Err(SendRefusal::QuotaExhausted)
        );
    }

    #[test]
    fn an_unknown_person_is_refused() {
        let registry = registry();
        assert_eq!(
            registry.check_send("opaque_unknown", NOW),
            Err(SendRefusal::UnknownPerson)
        );
    }

    #[test]
    fn expiry_removes_people_past_the_window() {
        let mut registry = registry();
        let person = registry.record_customer_write("wk1", "wm1", NOW, NOW);
        assert_eq!(registry.tracked_people(), 1);
        registry.expire(NOW + CUSTOMER_WINDOW_MS + 1);
        assert_eq!(registry.tracked_people(), 0);
        assert!(registry.resolve(&person).is_none());
    }

    #[test]
    fn the_refusal_reasons_carry_no_customer_value() {
        for refusal in [
            SendRefusal::WindowClosed,
            SendRefusal::QuotaExhausted,
            SendRefusal::UnknownPerson,
        ] {
            assert!(!refusal.code().contains("wm"));
            assert!(!refusal.message().contains("wm"));
        }
    }
}
