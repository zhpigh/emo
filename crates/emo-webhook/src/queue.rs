use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use zeroize::Zeroizing;

use crate::model::WebhookEvent;

type HmacSha256 = Hmac<sha2::Sha256>;

#[derive(Debug, Clone, Copy)]
pub struct DedupConfig {
    pub capacity: usize,
    pub ttl: Duration,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self {
            capacity: 4_096,
            ttl: Duration::from_secs(10 * 60),
        }
    }
}

struct DedupEntry {
    generation: u64,
    state: DedupEntryState,
    waiters: Vec<tokio::sync::oneshot::Sender<EventAcceptance>>,
}

#[derive(Clone, Copy)]
enum DedupEntryState {
    Pending,
    Committed {
        committed_at: Instant,
    },
    /// The daemon stopped waiting before it learned the acceptance outcome.
    /// The event may already be retained, so the reservation is kept for the
    /// replay window instead of being rolled back.
    Retained {
        retained_at: Instant,
    },
}

/// Bounded, memory-only deduplication. Pending reservations are never evicted;
/// committed entries expire from their true commit time, and entries retained
/// after an unknown acceptance outcome expire with the same replay window.
/// Raw event ids are not retained.
pub struct BoundedDedup {
    config: DedupConfig,
    key: Zeroizing<Vec<u8>>,
    entries: Mutex<DedupState>,
}

#[derive(Default)]
struct DedupState {
    by_key: HashMap<[u8; 32], DedupEntry>,
    next_generation: u64,
}

#[derive(Clone, Copy)]
pub struct DedupToken {
    key: [u8; 32],
    generation: u64,
}

pub enum DedupReservation {
    Reserved(DedupToken),
    Duplicate,
    InFlight(tokio::sync::oneshot::Receiver<EventAcceptance>),
    Backpressure,
}

impl BoundedDedup {
    pub fn new(config: DedupConfig, key: &[u8]) -> Self {
        assert!(config.capacity > 0);
        Self {
            config,
            key: Zeroizing::new(key.to_vec()),
            entries: Mutex::new(DedupState::default()),
        }
    }

    pub fn reserve(&self, connection_id: &str, event_id: &str) -> DedupReservation {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC accepts every key length");
        mac.update(b"emo-webhook-dedup-v1");
        mac.update(&[0]);
        mac.update(connection_id.as_bytes());
        mac.update(&[0]);
        mac.update(event_id.as_bytes());
        let key: [u8; 32] = mac.finalize().into_bytes().into();
        let mut state = self.entries.lock().unwrap();
        let now = Instant::now();

        // Expire each committed key against its own commit timestamp; pending
        // work remains pinned until the daemon pump resolves its reservation.
        // A retained reservation expires with the same replay window, so an
        // unknown outcome can never pin a key forever.
        state.by_key.retain(|_, entry| match entry.state {
            DedupEntryState::Pending => true,
            DedupEntryState::Committed { committed_at } => {
                now.duration_since(committed_at) < self.config.ttl
            }
            DedupEntryState::Retained { retained_at } => {
                now.duration_since(retained_at) < self.config.ttl
            }
        });

        if let Some(entry) = state.by_key.get_mut(&key) {
            if matches!(
                entry.state,
                DedupEntryState::Committed { .. } | DedupEntryState::Retained { .. }
            ) {
                return DedupReservation::Duplicate;
            }
            // A timed-out HTTP request drops its receiver. Keep only live
            // waiters so repeated timeouts cannot accumulate on a pinned key.
            entry.waiters.retain(|waiter| !waiter.is_closed());
            let (sender, receiver) = tokio::sync::oneshot::channel();
            entry.waiters.push(sender);
            return DedupReservation::InFlight(receiver);
        }

        if state.by_key.len() >= self.config.capacity {
            let oldest_committed = state
                .by_key
                .iter()
                .filter_map(|(key, entry)| match entry.state {
                    DedupEntryState::Pending | DedupEntryState::Retained { .. } => None,
                    DedupEntryState::Committed { committed_at } => Some((*key, committed_at)),
                })
                .min_by_key(|(_, committed_at)| *committed_at)
                .map(|(key, _)| key);
            if let Some(oldest) = oldest_committed {
                state.by_key.remove(&oldest);
            } else {
                // An unknown outcome expires by TTL, but capacity pressure may
                // retire it sooner than that, exactly like a committed entry.
                // Only truly pending work pins capacity without a bound.
                let oldest_retained = state
                    .by_key
                    .iter()
                    .filter_map(|(key, entry)| match entry.state {
                        DedupEntryState::Retained { retained_at } => Some((*key, retained_at)),
                        DedupEntryState::Pending | DedupEntryState::Committed { .. } => None,
                    })
                    .min_by_key(|(_, retained_at)| *retained_at)
                    .map(|(key, _)| key);
                if let Some(oldest) = oldest_retained {
                    state.by_key.remove(&oldest);
                } else {
                    return DedupReservation::Backpressure;
                }
            }
        }

        let generation = state.next_generation;
        state.next_generation = state.next_generation.wrapping_add(1);
        state.by_key.insert(
            key,
            DedupEntry {
                generation,
                state: DedupEntryState::Pending,
                waiters: Vec::new(),
            },
        );
        DedupReservation::Reserved(DedupToken { key, generation })
    }

    pub fn commit(&self, token: DedupToken) {
        let mut state = self.entries.lock().unwrap();
        let Some(entry) = state.by_key.get_mut(&token.key) else {
            return;
        };
        if entry.generation != token.generation {
            return;
        }
        entry.state = DedupEntryState::Committed {
            committed_at: Instant::now(),
        };
        for waiter in entry.waiters.drain(..) {
            let _ = waiter.send(EventAcceptance::Accepted);
        }
    }

    pub fn rollback(&self, token: DedupToken, outcome: EventAcceptance) {
        let mut state = self.entries.lock().unwrap();
        if state
            .by_key
            .get(&token.key)
            .is_none_or(|entry| entry.generation != token.generation)
        {
            return;
        }
        if let Some(entry) = state.by_key.remove(&token.key) {
            for waiter in entry.waiters {
                let _ = waiter.send(outcome);
            }
        }
    }

    /// Keep the reservation for an event whose acceptance outcome is unknown.
    ///
    /// The daemon may already have retained the event, so rolling the
    /// reservation back would let a gateway retry be accepted a second time.
    /// The retained entry expires with the replay window and can be retired
    /// under capacity pressure, so it never pins the dedupe table forever.
    pub fn retain(&self, token: DedupToken) {
        let mut state = self.entries.lock().unwrap();
        let Some(entry) = state.by_key.get_mut(&token.key) else {
            return;
        };
        if entry.generation != token.generation {
            return;
        }
        entry.state = DedupEntryState::Retained {
            retained_at: Instant::now(),
        };
        for waiter in entry.waiters.drain(..) {
            let _ = waiter.send(EventAcceptance::Unknown);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuePushError {
    Full,
    Closed,
}

/// Shared cancellation and finalization state for one reserved event. The HTTP
/// task may cancel only before the daemon pump claims it; after that, the pump
/// alone resolves the dedup reservation.
#[derive(Clone)]
pub struct EventAcceptanceHandle(Arc<AcceptanceInner>);

impl std::fmt::Debug for EventAcceptanceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventAcceptanceHandle")
            .field("state", &self.0.state.load(Ordering::Acquire))
            .finish()
    }
}

struct AcceptanceInner {
    state: AtomicU8, // pending=0, started=1, cancelled=2, resolved=3
    dedup: Arc<BoundedDedup>,
    token: DedupToken,
    completion: Mutex<Option<tokio::sync::oneshot::Sender<EventAcceptance>>>,
}

impl EventAcceptanceHandle {
    pub fn new(
        dedup: Arc<BoundedDedup>,
        token: DedupToken,
    ) -> (Self, tokio::sync::oneshot::Receiver<EventAcceptance>) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        (
            Self(Arc::new(AcceptanceInner {
                state: AtomicU8::new(0),
                dedup,
                token,
                completion: Mutex::new(Some(sender)),
            })),
            receiver,
        )
    }

    /// Claims processing. False means HTTP already cancelled before work began.
    pub fn try_start(&self) -> bool {
        self.0
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Cancel only work which the pump has not started. The pump later observes
    /// this state and rolls back the reservation before discarding the event.
    pub fn cancel_if_pending(&self) -> bool {
        if self
            .0
            .state
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.finish(EventAcceptance::Failed);
        true
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.state.load(Ordering::Acquire) == 2
    }

    pub fn finish(&self, outcome: EventAcceptance) {
        loop {
            let state = self.0.state.load(Ordering::Acquire);
            if state == 3
                || ((state == 0 || state == 2)
                    && outcome != EventAcceptance::Failed
                    && outcome != EventAcceptance::Unknown)
            {
                return;
            }
            if self
                .0
                .state
                .compare_exchange(state, 3, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
        match outcome {
            EventAcceptance::Accepted => self.0.dedup.commit(self.0.token),
            // The outcome is unknown, so the event may already be retained.
            // Keep the reservation instead of rolling it back.
            EventAcceptance::Unknown => self.0.dedup.retain(self.0.token),
            EventAcceptance::Rejected | EventAcceptance::Failed => {
                self.0.dedup.rollback(self.0.token, outcome)
            }
        }
        if let Some(sender) = self.0.completion.lock().unwrap().take() {
            let _ = sender.send(outcome);
        }
    }
}

/// A queued event is not acknowledged until the daemon reports acceptance.
#[derive(Debug)]
pub struct PendingWebhookEvent {
    event: Option<WebhookEvent>,
    acceptance: Option<EventAcceptanceHandle>,
}

impl PendingWebhookEvent {
    pub fn new(event: WebhookEvent, acceptance: EventAcceptanceHandle) -> Self {
        Self {
            event: Some(event),
            acceptance: Some(acceptance),
        }
    }

    pub fn acceptance(&self) -> &EventAcceptanceHandle {
        self.acceptance
            .as_ref()
            .expect("pending acceptance is present")
    }

    pub fn into_parts(mut self) -> (WebhookEvent, EventAcceptanceHandle) {
        (
            self.event.take().expect("pending event is present"),
            self.acceptance
                .take()
                .expect("pending acceptance is present"),
        )
    }
}

impl Drop for PendingWebhookEvent {
    fn drop(&mut self) {
        if let Some(acceptance) = self.acceptance.take() {
            acceptance.finish(EventAcceptance::Failed);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAcceptance {
    Accepted,
    Rejected,
    Failed,
    /// The daemon stopped waiting before the channel reported an outcome. The
    /// event may already be retained, so the dedupe reservation is kept for the
    /// replay window and a retry is not accepted a second time.
    Unknown,
}

#[derive(Clone)]
pub struct EventQueue {
    sender: tokio::sync::mpsc::Sender<PendingWebhookEvent>,
}

impl EventQueue {
    pub fn new(capacity: usize) -> (Self, tokio::sync::mpsc::Receiver<PendingWebhookEvent>) {
        assert!(capacity > 0);
        let (sender, receiver) = tokio::sync::mpsc::channel(capacity);
        (Self { sender }, receiver)
    }

    pub fn try_push(
        &self,
        event: WebhookEvent,
        acceptance: EventAcceptanceHandle,
    ) -> Result<(), QueuePushError> {
        self.sender
            .try_send(PendingWebhookEvent::new(event, acceptance))
            .map_err(|error| match error {
                tokio::sync::mpsc::error::TrySendError::Full(_) => QueuePushError::Full,
                tokio::sync::mpsc::error::TrySendError::Closed(_) => QueuePushError::Closed,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ContentScope, WebhookCapability, WebhookEnvelope, opaque_ref};
    use emo_core::{MessageKind, SecretBytes};

    fn event(id: &str) -> WebhookEvent {
        let secret = b"dedup-secret";
        WebhookEvent {
            envelope: WebhookEnvelope {
                channel: "douyin".into(),
                connection_id: "conn-1".into(),
                event_id: opaque_ref(secret, "event", id),
                event_type: "message.received".into(),
                occurred_at: 1,
                received_at: 2,
                sender_ref: None,
                conversation_ref: Some(opaque_ref(secret, "conversation", "conv-1")),
                message_ref: None,
                content_scope: ContentScope::MemoryOnly,
                capabilities: vec![WebhookCapability::InboundEvent],
            },
            body: SecretBytes::from_text("synthetic"),
            kind: MessageKind::Text,
            reply_to: None,
            attachments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn dedup_is_bounded_scoped_and_rollback_safe() {
        let dedup = BoundedDedup::new(
            DedupConfig {
                capacity: 1,
                ttl: Duration::from_secs(60),
            },
            b"gateway-token",
        );
        let DedupReservation::Reserved(token) = dedup.reserve("conn-1", "event-1") else {
            panic!("first event must reserve");
        };
        dedup.rollback(token, EventAcceptance::Failed);
        let DedupReservation::Reserved(stale) = dedup.reserve("conn-1", "event-1") else {
            panic!("first event must reserve");
        };
        let DedupReservation::InFlight(waiter) = dedup.reserve("conn-1", "event-1") else {
            panic!("pending duplicate must wait");
        };
        dedup.commit(stale);
        assert_eq!(waiter.await, Ok(EventAcceptance::Accepted));
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::Duplicate
        ));
        let DedupReservation::Reserved(retry) = dedup.reserve("conn-2", "event-1") else {
            panic!("scoped event must reserve");
        };
        dedup.rollback(retry, EventAcceptance::Failed);
        assert!(matches!(
            dedup.reserve("conn-2", "event-1"),
            DedupReservation::Reserved(_)
        ));
        assert_eq!(dedup.len(), 1);
    }

    #[tokio::test]
    async fn unknown_acceptance_retains_the_dedupe_reservation() {
        let dedup = Arc::new(BoundedDedup::new(
            DedupConfig {
                capacity: 2,
                ttl: Duration::from_secs(60),
            },
            b"gateway-token",
        ));
        let DedupReservation::Reserved(token) = dedup.reserve("instagram", "event-1") else {
            panic!("first delivery must reserve");
        };
        let (acceptance, completion) = EventAcceptanceHandle::new(Arc::clone(&dedup), token);
        assert!(acceptance.try_start());

        acceptance.finish(EventAcceptance::Unknown);
        assert_eq!(completion.await, Ok(EventAcceptance::Unknown));
        assert!(matches!(
            dedup.reserve("instagram", "event-1"),
            DedupReservation::Duplicate
        ));
    }

    #[tokio::test]
    async fn retained_reservations_expire_after_the_replay_window() {
        let dedup = Arc::new(BoundedDedup::new(
            DedupConfig {
                capacity: 2,
                ttl: Duration::from_millis(40),
            },
            b"gateway-token",
        ));
        let DedupReservation::Reserved(token) = dedup.reserve("instagram", "event-1") else {
            panic!("first delivery must reserve");
        };
        let (acceptance, _) = EventAcceptanceHandle::new(Arc::clone(&dedup), token);
        assert!(acceptance.try_start());
        acceptance.finish(EventAcceptance::Unknown);
        assert!(matches!(
            dedup.reserve("instagram", "event-1"),
            DedupReservation::Duplicate
        ));

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(matches!(
            dedup.reserve("instagram", "event-1"),
            DedupReservation::Reserved(_)
        ));
    }

    #[tokio::test]
    async fn stale_tokens_cannot_commit_or_roll_back_a_replacement_reservation() {
        let dedup = BoundedDedup::new(
            DedupConfig {
                capacity: 2,
                ttl: Duration::from_secs(60),
            },
            b"gateway-token",
        );
        let DedupReservation::Reserved(stale) = dedup.reserve("conn-1", "event-1") else {
            panic!("first event must reserve");
        };
        dedup.rollback(stale, EventAcceptance::Failed);
        let DedupReservation::Reserved(replacement) = dedup.reserve("conn-1", "event-1") else {
            panic!("rolled-back event must be reservable again");
        };

        dedup.commit(stale);
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::InFlight(_)
        ));
        dedup.rollback(stale, EventAcceptance::Failed);
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::InFlight(_)
        ));

        dedup.rollback(replacement, EventAcceptance::Failed);
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::Reserved(_)
        ));
    }

    #[tokio::test]
    async fn in_flight_entries_are_pinned_and_capacity_backpressures_new_ids() {
        let dedup = BoundedDedup::new(
            DedupConfig {
                capacity: 1,
                ttl: Duration::from_millis(1),
            },
            b"gateway-token",
        );
        let DedupReservation::Reserved(a) = dedup.reserve("conn-1", "A") else {
            panic!("A must reserve");
        };
        tokio::time::sleep(Duration::from_millis(5)).await;

        assert!(matches!(
            dedup.reserve("conn-1", "B"),
            DedupReservation::Backpressure
        ));
        assert!(matches!(
            dedup.reserve("conn-1", "A"),
            DedupReservation::InFlight(_)
        ));

        dedup.commit(a);
        assert!(matches!(
            dedup.reserve("conn-1", "A"),
            DedupReservation::Duplicate
        ));
    }

    #[tokio::test]
    async fn committed_ttl_starts_at_each_actual_commit_time() {
        let dedup = BoundedDedup::new(
            DedupConfig {
                capacity: 2,
                ttl: Duration::from_millis(350),
            },
            b"gateway-token",
        );
        let DedupReservation::Reserved(a) = dedup.reserve("conn-1", "A") else {
            panic!("A must reserve");
        };
        let DedupReservation::Reserved(b) = dedup.reserve("conn-1", "B") else {
            panic!("B must reserve");
        };

        dedup.commit(b);
        tokio::time::sleep(Duration::from_millis(300)).await;
        dedup.commit(a);
        tokio::time::sleep(Duration::from_millis(150)).await;

        assert!(matches!(
            dedup.reserve("conn-1", "B"),
            DedupReservation::Reserved(_)
        ));
        assert!(matches!(
            dedup.reserve("conn-1", "A"),
            DedupReservation::Duplicate
        ));
    }

    #[tokio::test]
    async fn pending_timeout_cancels_but_started_work_stays_reserved() {
        let dedup = Arc::new(BoundedDedup::new(
            DedupConfig {
                capacity: 2,
                ttl: Duration::from_secs(60),
            },
            b"gateway-token",
        ));
        let DedupReservation::Reserved(pending_token) = dedup.reserve("conn-1", "pending") else {
            panic!("pending event must reserve");
        };
        let (pending, _) = EventAcceptanceHandle::new(Arc::clone(&dedup), pending_token);
        assert!(pending.cancel_if_pending());
        assert!(matches!(
            dedup.reserve("conn-1", "pending"),
            DedupReservation::Reserved(_)
        ));

        let DedupReservation::Reserved(started_token) = dedup.reserve("conn-1", "started") else {
            panic!("started event must reserve");
        };
        let (started, _) = EventAcceptanceHandle::new(Arc::clone(&dedup), started_token);
        assert!(started.try_start());
        assert!(!started.cancel_if_pending());
        assert!(matches!(
            dedup.reserve("conn-1", "started"),
            DedupReservation::InFlight(_)
        ));
        started.finish(EventAcceptance::Failed);
    }

    #[tokio::test]
    async fn dropping_queued_event_rolls_back_its_reservation() {
        let dedup = Arc::new(BoundedDedup::new(DedupConfig::default(), b"gateway-token"));
        let DedupReservation::Reserved(token) = dedup.reserve("conn-1", "drop-me") else {
            panic!("event must reserve");
        };
        let (acceptance, _) = EventAcceptanceHandle::new(Arc::clone(&dedup), token);
        drop(PendingWebhookEvent::new(event("drop-me"), acceptance));
        assert!(matches!(
            dedup.reserve("conn-1", "drop-me"),
            DedupReservation::Reserved(_)
        ));
    }

    #[tokio::test]
    async fn queue_reports_full_and_closed_without_disk_spool() {
        let (queue, mut receiver) = EventQueue::new(1);
        let dedup = Arc::new(BoundedDedup::new(DedupConfig::default(), b"queue-test"));
        let DedupReservation::Reserved(first) = dedup.reserve("conn-1", "event-1") else {
            panic!("first event must reserve");
        };
        let (acceptance, _) = EventAcceptanceHandle::new(Arc::clone(&dedup), first);
        assert!(queue.try_push(event("1"), acceptance).is_ok());
        let DedupReservation::Reserved(second) = dedup.reserve("conn-1", "event-2") else {
            panic!("second event must reserve");
        };
        let (acceptance, _) = EventAcceptanceHandle::new(Arc::clone(&dedup), second);
        assert_eq!(
            queue.try_push(event("2"), acceptance),
            Err(QueuePushError::Full)
        );
        assert!(receiver.recv().await.is_some());
        receiver.close();
        let DedupReservation::Reserved(third) = dedup.reserve("conn-1", "event-3") else {
            panic!("third event must reserve");
        };
        let (acceptance, _) = EventAcceptanceHandle::new(Arc::clone(&dedup), third);
        assert_eq!(
            queue.try_push(event("3"), acceptance),
            Err(QueuePushError::Closed)
        );
    }
}
