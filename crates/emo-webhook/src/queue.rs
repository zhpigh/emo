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

#[derive(Debug)]
struct DedupEntry {
    inserted_at: Instant,
}

/// Bounded, memory-only deduplication. Keys are HMACs of connection/event ids;
/// raw event ids are not retained. Reservations are rolled back if enqueueing
/// fails so a retry after 429/503 is not falsely acknowledged as a duplicate.
pub struct BoundedDedup {
    config: DedupConfig,
    key: Zeroizing<Vec<u8>>,
    entries: Mutex<DedupState>,
}

#[derive(Default)]
struct DedupState {
    by_key: HashMap<[u8; 32], DedupEntry>,
    order: VecDeque<[u8; 32]>,
}

pub struct DedupToken {
    key: [u8; 32],
}

pub enum DedupReservation {
    Reserved(DedupToken),
    Duplicate,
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
            state.by_key.remove(&front);
        }
        if state.by_key.contains_key(&key) {
            return DedupReservation::Duplicate;
        }
        while state.order.len() >= self.config.capacity {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            state.by_key.remove(&oldest);
        }
        state.order.push_back(key);
        state.by_key.insert(key, DedupEntry { inserted_at: now });
        DedupReservation::Reserved(DedupToken { key })
    }

    pub fn rollback(&self, token: DedupToken) {
        let mut state = self.entries.lock().unwrap();
        state.by_key.remove(&token.key);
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

#[derive(Clone)]
pub struct EventQueue {
    sender: tokio::sync::mpsc::Sender<WebhookEvent>,
}

impl EventQueue {
    pub fn new(capacity: usize) -> (Self, tokio::sync::mpsc::Receiver<WebhookEvent>) {
        assert!(capacity > 0);
        let (sender, receiver) = tokio::sync::mpsc::channel(capacity);
        (Self { sender }, receiver)
    }

    pub fn try_push(&self, event: WebhookEvent) -> Result<(), QueuePushError> {
        self.sender.try_send(event).map_err(|error| match error {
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

    #[test]
    fn dedup_is_bounded_scoped_and_rollback_safe() {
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
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::Duplicate
        ));
        dedup.rollback(token);
        assert!(matches!(
            dedup.reserve("conn-1", "event-1"),
            DedupReservation::Reserved(_)
        ));
        assert!(matches!(
            dedup.reserve("conn-2", "event-1"),
            DedupReservation::Reserved(_)
        ));
        assert_eq!(dedup.len(), 1);
    }

    #[tokio::test]
    async fn queue_reports_full_and_closed_without_disk_spool() {
        let (queue, mut receiver) = EventQueue::new(1);
        assert!(queue.try_push(event("1")).is_ok());
        assert_eq!(queue.try_push(event("2")), Err(QueuePushError::Full));
        assert!(receiver.recv().await.is_some());
        receiver.close();
        assert_eq!(queue.try_push(event("3")), Err(QueuePushError::Closed));
    }
}
