use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

/// Raw provider identifiers exist only in this bounded in-memory reply cache.
/// They are never placed in envelopes, task facts, diagnostics, or logs.
#[derive(Clone)]
pub(crate) struct RawReply {
    pub(crate) recipient_id: Zeroizing<String>,
    pub(crate) message_id: Zeroizing<String>,
}

struct PendingReply {
    raw: RawReply,
    staged_at: Instant,
}

#[derive(Default)]
struct PendingReplies {
    by_ref: HashMap<String, PendingReply>,
    order: VecDeque<String>,
}

impl PendingReplies {
    fn prune(&mut self, ttl: Duration) {
        let now = Instant::now();
        while let Some(front) = self.order.front() {
            let expired = self
                .by_ref
                .get(front)
                .is_none_or(|entry| now.duration_since(entry.staged_at) > ttl);
            if !expired {
                break;
            }
            let key = self.order.pop_front().expect("front exists");
            self.by_ref.remove(&key);
        }
    }

    fn insert(&mut self, key: String, raw: RawReply, ttl: Duration) {
        self.prune(ttl);
        if self.by_ref.contains_key(&key) {
            self.order.retain(|existing| existing != &key);
        }
        self.by_ref.insert(
            key.clone(),
            PendingReply {
                raw,
                staged_at: Instant::now(),
            },
        );
        self.order.push_back(key);
    }

    fn take(&mut self, key: &str) -> Option<RawReply> {
        self.order.retain(|existing| existing != key);
        self.by_ref.remove(key).map(|entry| entry.raw)
    }
}

struct AcceptedReply {
    raw: RawReply,
    accepted_at: Instant,
}

#[derive(Default)]
struct AcceptedReplies {
    by_ref: HashMap<String, AcceptedReply>,
    order: VecDeque<String>,
}

impl AcceptedReplies {
    fn prune(&mut self, ttl: Duration) {
        let now = Instant::now();
        while let Some(front) = self.order.front() {
            let expired = self
                .by_ref
                .get(front)
                .is_none_or(|entry| now.duration_since(entry.accepted_at) > ttl);
            if !expired {
                break;
            }
            let key = self.order.pop_front().expect("front exists");
            self.by_ref.remove(&key);
        }
    }

    fn insert(&mut self, key: String, raw: RawReply, ttl: Duration) {
        self.prune(ttl);
        if self.by_ref.contains_key(&key) {
            self.order.retain(|existing| existing != &key);
        }
        self.by_ref.insert(
            key.clone(),
            AcceptedReply {
                raw,
                accepted_at: Instant::now(),
            },
        );
        self.order.push_back(key);
    }

    fn resolve(&mut self, key: &str, recipient_id: &str, ttl: Duration) -> Option<RawReply> {
        self.prune(ttl);
        let entry = self.by_ref.get(key)?;
        if entry.raw.recipient_id.as_str() != recipient_id {
            return None;
        }
        Some(entry.raw.clone())
    }
}

pub(crate) struct InstagramInboundState {
    capacity: usize,
    ttl: Duration,
    pending: Mutex<PendingReplies>,
    accepted: Mutex<AcceptedReplies>,
}

fn pending_key(event_type: &str, message_ref: &str) -> String {
    format!("{event_type}\0{message_ref}")
}

impl InstagramInboundState {
    pub(crate) fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl,
            pending: Mutex::new(PendingReplies::default()),
            accepted: Mutex::new(AcceptedReplies::default()),
        }
    }

    /// Stage a reply candidate while validating a provider batch. It is moved
    /// into the channel queue by `take_pending_reply` and committed only after
    /// the daemon accepts the corresponding event.
    pub(crate) fn stage_reply(
        &self,
        event_type: &str,
        message_ref: &str,
        recipient_id: &str,
        message_id: &str,
    ) {
        let mut pending = self.pending.lock().unwrap();
        pending.insert(
            pending_key(event_type, message_ref),
            RawReply {
                recipient_id: Zeroizing::new(recipient_id.to_owned()),
                message_id: Zeroizing::new(message_id.to_owned()),
            },
            self.ttl,
        );
        while pending.order.len() > self.capacity {
            let key = pending.order.pop_front().expect("bounded pending queue");
            pending.by_ref.remove(&key);
        }
    }

    pub(crate) fn take_pending_reply(
        &self,
        event_type: Option<&str>,
        message_ref: &str,
    ) -> Option<RawReply> {
        let key = pending_key(event_type.unwrap_or(""), message_ref);
        self.pending.lock().unwrap().take(&key)
    }

    pub(crate) fn commit_reply(&self, message_ref: &str, raw: RawReply) {
        let mut accepted = self.accepted.lock().unwrap();
        accepted.insert(message_ref.to_owned(), raw, self.ttl);
        while accepted.order.len() > self.capacity {
            let key = accepted.order.pop_front().expect("bounded accepted queue");
            accepted.by_ref.remove(&key);
        }
    }

    pub(crate) fn resolve_reply(&self, message_ref: &str, recipient_id: &str) -> Option<RawReply> {
        self.accepted
            .lock()
            .unwrap()
            .resolve(message_ref, recipient_id, self.ttl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_reply_mappings_are_scoped_by_event_type() {
        let state = InstagramInboundState::new(2, Duration::from_secs(60));
        state.stage_reply("message.text", "opaque_same", "igsid-1", "mid.text");
        assert!(
            state
                .take_pending_reply(Some("message.deleted"), "opaque_same")
                .is_none()
        );
        let text = state
            .take_pending_reply(Some("message.text"), "opaque_same")
            .unwrap();
        assert_eq!(text.message_id.as_str(), "mid.text");
    }

    #[test]
    fn reply_cache_is_bounded_and_recipient_scoped() {
        let state = InstagramInboundState::new(1, Duration::from_secs(60));
        state.stage_reply("message.text", "opaque_a", "igsid-1", "mid.a");
        state.stage_reply("message.attachment", "opaque_b", "igsid-2", "mid.b");
        assert!(
            state
                .take_pending_reply(Some("message.text"), "opaque_a")
                .is_none()
        );
        let raw = state
            .take_pending_reply(Some("message.attachment"), "opaque_b")
            .unwrap();
        state.commit_reply("opaque_b", raw);
        assert!(state.resolve_reply("opaque_b", "igsid-1").is_none());
        assert_eq!(
            state
                .resolve_reply("opaque_b", "igsid-2")
                .unwrap()
                .message_id
                .as_str(),
            "mid.b"
        );
        state.stage_reply("message.text", "opaque_c", "igsid-3", "mid.c");
        let raw = state
            .take_pending_reply(Some("message.text"), "opaque_c")
            .unwrap();
        state.commit_reply("opaque_c", raw);
        assert!(state.resolve_reply("opaque_b", "igsid-2").is_none());
    }
}
