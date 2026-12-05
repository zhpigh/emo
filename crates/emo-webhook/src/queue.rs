use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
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
    inserted_at: Instant,
    generation: u64,
    accepted: bool,
    waiters: Vec<tokio::sync::oneshot::Sender<EventAcceptance>>,
}

/// Bounded, memory-only deduplication. Keys are HMACs of connection/event ids;
/// raw event ids are not retained. Reservations commit only after daemon
/// acceptance and roll back on rejection, failure, or timeout so retries are not
/// falsely acknowledged as duplicates.
pub struct BoundedDedup {
    config: DedupConfig,
    key: Zeroizing<Vec<u8>>,
    entries: Mutex<DedupState>,
}

#[derive(Default)]
struct DedupState {
    by_key: HashMap<[u8; 32], DedupEntry>,
    order: VecDeque<[u8; 32]>,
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
        while let Some(front) = state.order.front().copied() {
            let expired = state
                .by_key
                .get(&front)
                .is_some_and(|entry| now.duration_since(entry.inserted_at) >= self.config.ttl);
            if !expired {
                break;
            }
            state.order.pop_front();
            if let Some(expired) = state.by_key.remove(&front) {
                for waiter in expired.waiters {
                    let _ = waiter.send(EventAcceptance::Failed);
                }
            }
        }
        if let Some(entry) = state.by_key.get_mut(&key) {
            if entry.accepted {
                return DedupReservation::Duplicate;
            }
            let (sender, receiver) = tokio::sync::oneshot::channel();
            entry.waiters.push(sender);
            return DedupReservation::InFlight(receiver);
        }
        while state.order.len() >= self.config.capacity {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some(evicted) = state.by_key.remove(&oldest) {
                for waiter in evicted.waiters {
                    let _ = waiter.send(EventAcceptance::Failed);
                }
            }
        }
        let generation = state.next_generation;
        state.next_generation = state.next_generation.wrapping_add(1);
        state.order.push_back(key);
        state.by_key.insert(
            key,
            DedupEntry {
                inserted_at: now,
                generation,
                accepted: false,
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
        entry.accepted = true;
        entry.inserted_at = Instant::now();
        for waiter in entry.waiters.drain(..) {
            let _ = waiter.send(EventAcceptance::Accepted);
        }
    }

    pub fn rollback(&self, token: DedupToken) {
        let mut state = self.entries.lock().unwrap();
        if !state
            .by_key
            .get(&token.key)
            .is_some_and(|entry| entry.generation == token.generation)
        {
            return;
        }
        if let Some(evicted) = state.by_key.remove(&token.key) {
            for waiter in evicted.waiters {
                let _ = waiter.send(EventAcceptance::Rejected);
            }
        }
        state.order.retain(|key| *key != token.key);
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

/// A queued event is not acknowledged until the daemon reports that it passed
/// validation, policy, task-fact storage, ring retention, and subscriber fanout.
#[derive(Debug)]
pub struct PendingWebhookEvent {
    pub event: WebhookEvent,
    pub completion: tokio::sync::oneshot::Sender<EventAcceptance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAcceptance {
    Accepted,
    Rejected,
    Failed,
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
        completion: tokio::sync::oneshot::Sender<EventAcceptance>,
    ) -> Result<(), QueuePushError> {
        self.sender
            .try_send(PendingWebhookEvent { event, completion })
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
    use emo_core::SecretBytes;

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
        let DedupReservation::InFlight(waiter) = dedup.reserve("conn-1", "event-1") else {
            panic!("pending duplicate must wait");
        };
        dedup.commit(token);
        assert_eq!(waiter.await, Ok(EventAcceptance::Accepted));
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::Duplicate
        ));
        let DedupReservation::Reserved(retry) = dedup.reserve("conn-2", "event-1") else {
            panic!("scoped event must reserve");
        };
        dedup.rollback(retry);
        assert!(matches!(
            dedup.reserve("conn-2", "event-1"),
            DedupReservation::Reserved(_)
        ));
        assert_eq!(dedup.len(), 1);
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
        dedup
            .entries
            .lock()
            .unwrap()
            .by_key
            .values_mut()
            .for_each(|entry| {
                entry.inserted_at = Instant::now() - Duration::from_secs(61);
            });
        let DedupReservation::Reserved(replacement) = dedup.reserve("conn-1", "event-1") else {
            panic!("expired event must reserve again");
        };

        dedup.commit(stale);
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::InFlight(_)
        ));
        dedup.rollback(stale);
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::InFlight(_)
        ));

        dedup.rollback(replacement);
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::Reserved(_)
        ));
    }

    #[tokio::test]
    async fn queue_reports_full_and_closed_without_disk_spool() {
        let (queue, mut receiver) = EventQueue::new(1);
        let (completion, _) = tokio::sync::oneshot::channel();
        assert!(queue.try_push(event("1"), completion).is_ok());
        let (completion, _) = tokio::sync::oneshot::channel();
        assert_eq!(
            queue.try_push(event("2"), completion),
            Err(QueuePushError::Full)
        );
        assert!(receiver.recv().await.is_some());
        receiver.close();
        let (completion, _) = tokio::sync::oneshot::channel();
        assert_eq!(
            queue.try_push(event("3"), completion),
            Err(QueuePushError::Closed)
        );
    }
}
