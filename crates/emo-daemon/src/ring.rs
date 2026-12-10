use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use emo_core::{ConversationInfo, InboundMessage, MessageView, SecretBytes};
use serde_json::Value;

#[derive(Debug, Clone, Copy)]
pub struct RingConfig {
    pub max_messages: usize,
    pub max_bytes: usize,
    pub ttl: Duration,
}

impl Default for RingConfig {
    fn default() -> Self {
        Self {
            max_messages: 1_024,
            max_bytes: 8 * 1024 * 1024,
            ttl: Duration::from_secs(10 * 60),
        }
    }
}

#[derive(Debug)]
pub struct RingPage {
    pub messages: Vec<MessageView>,
    pub overflow: bool,
}

#[derive(Debug)]
struct StoredMessage {
    inserted_at: Instant,
    message: InboundMessage,
    email_metadata: Option<Value>,
    email_metadata_bytes: usize,
}

/// Bounded in-memory ring. Evicted messages are dropped, which zeroizes their
/// plaintext through SecretBytes. No part of this type performs disk I/O.
#[derive(Debug)]
pub struct BoundedRing {
    config: RingConfig,
    messages: VecDeque<StoredMessage>,
    bytes: usize,
}

impl BoundedRing {
    pub fn new(config: RingConfig) -> Self {
        assert!(config.max_messages > 0);
        assert!(config.max_bytes > 0);
        Self {
            config,
            messages: VecDeque::new(),
            bytes: 0,
        }
    }

    /// Returns whether one message and its metadata can fit in the configured
    /// byte budget. `push_with_email_metadata` may evict older entries, so this
    /// is the only non-retainable case.
    pub fn can_retain(&self, body_size: usize, email_metadata: Option<&Value>) -> bool {
        body_size.saturating_add(email_metadata.map(serialized_bytes).unwrap_or(0))
            <= self.config.max_bytes
    }

    /// Returns false when one message alone exceeds the byte budget.
    pub fn push(&mut self, message: InboundMessage) -> bool {
        self.push_with_email_metadata(message, None)
    }

    /// Retain a message with an optional metadata-only email view. Metadata is
    /// bounded by the same count/byte budget as its message and is evicted with
    /// it, so no orphaned metadata survives count, byte, or TTL eviction.
    pub fn push_with_email_metadata(
        &mut self,
        message: InboundMessage,
        email_metadata: Option<Value>,
    ) -> bool {
        self.prune();
        let email_metadata_bytes = email_metadata.as_ref().map(serialized_bytes).unwrap_or(0);
        let size = message.body.len().saturating_add(email_metadata_bytes);
        if size > self.config.max_bytes {
            return false;
        }
        while self.messages.len() >= self.config.max_messages
            || self.bytes.saturating_add(size) > self.config.max_bytes
        {
            if self.messages.pop_front().is_none() {
                break;
            }
            self.recalculate_bytes();
        }
        self.bytes += size;
        self.messages.push_back(StoredMessage {
            inserted_at: Instant::now(),
            message,
            email_metadata,
            email_metadata_bytes,
        });
        true
    }

    pub fn read(
        &mut self,
        conversation_id: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Vec<MessageView> {
        self.read_page(conversation_id, after, limit).messages
    }

    /// Read one count-bounded page and report whether matching messages remain.
    /// The daemon applies the exact serialized IPC byte bound to this page.
    pub fn read_page(
        &mut self,
        conversation_id: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> RingPage {
        self.prune();
        let limit = limit.clamp(1, 100);
        let start = after
            .and_then(|id| {
                self.messages
                    .iter()
                    .position(|item| item.message.envelope.message_id == id)
            })
            .map_or(0, |index| index + 1);
        let mut matching = self.messages.iter().skip(start).filter(|item| {
            conversation_id.is_none_or(|id| item.message.envelope.conversation_id == id)
        });
        let mut messages = Vec::with_capacity(limit);
        for item in matching.by_ref().take(limit) {
            let mut view = MessageView::from(item.message.clone());
            if let Some(metadata) = &item.email_metadata {
                view.email = Some(metadata.clone());
            }
            messages.push(view);
        }
        RingPage {
            overflow: matching.next().is_some(),
            messages,
        }
    }

    pub fn conversations(&mut self) -> Vec<ConversationInfo> {
        self.prune();
        let mut grouped: BTreeMap<(String, String), (i64, usize)> = BTreeMap::new();
        for stored in &self.messages {
            let key = (
                stored.message.envelope.source.clone(),
                stored.message.envelope.conversation_id.clone(),
            );
            let entry = grouped.entry(key).or_insert((0, 0));
            entry.0 = entry.0.max(stored.message.envelope.timestamp);
            entry.1 += 1;
        }
        grouped
            .into_iter()
            .map(
                |((source, conversation_id), (last_activity, message_count))| ConversationInfo {
                    source,
                    conversation_id,
                    last_activity,
                    message_count,
                },
            )
            .collect()
    }

    /// The body of one retained message, addressed by its source reference.
    ///
    /// The body is copied out of the ring's bounded memory and is never
    /// written to disk. A message that was evicted or expired is simply
    /// absent, so the caller fails closed instead of reading a stale body.
    pub fn body_for(&mut self, source: &emo_collab::SourceRef) -> Option<SecretBytes> {
        self.prune();
        self.messages
            .iter()
            .find(|stored| {
                stored.message.envelope.source == source.channel
                    && stored.message.envelope.conversation_id == source.conversation_id
                    && stored.message.envelope.message_id == source.message_id
            })
            .map(|stored| stored.message.body.clone())
    }

    pub fn stats(&self) -> RingStats {
        RingStats {
            messages: self.messages.len(),
            bytes: self.bytes,
            max_messages: self.config.max_messages,
            max_bytes: self.config.max_bytes,
            ttl_seconds: self.config.ttl.as_secs(),
        }
    }

    fn prune(&mut self) {
        while self
            .messages
            .front()
            .is_some_and(|item| item.inserted_at.elapsed() >= self.config.ttl)
        {
            self.messages.pop_front();
        }
        self.recalculate_bytes();
    }

    fn recalculate_bytes(&mut self) {
        self.bytes = self
            .messages
            .iter()
            .map(|item| {
                item.message
                    .body
                    .len()
                    .saturating_add(item.email_metadata_bytes)
            })
            .sum();
    }
}

fn serialized_bytes(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RingStats {
    pub messages: usize,
    pub bytes: usize,
    pub max_messages: usize,
    pub max_bytes: usize,
    pub ttl_seconds: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use emo_core::{Envelope, MessageKind, SecretBytes};
    use serde_json::json;

    fn message(id: &str, text: &str) -> InboundMessage {
        let envelope = Envelope::new(
            "fake",
            "conv-1",
            id,
            "sender",
            MessageKind::Text,
            text.len(),
            None,
            Vec::new(),
        );
        InboundMessage::new(envelope, SecretBytes::from_text(text))
    }

    #[test]
    fn enforces_count_and_byte_bounds() {
        let mut ring = BoundedRing::new(RingConfig {
            max_messages: 2,
            max_bytes: 5,
            ttl: Duration::from_secs(60),
        });
        assert!(ring.push(message("1", "abc")));
        assert!(ring.push(message("2", "de")));
        assert!(ring.push(message("3", "f")));
        assert_eq!(ring.stats().messages, 2);
        assert_eq!(ring.stats().bytes, 3);
        assert_eq!(ring.read(None, None, 10)[0].envelope.message_id, "2");
        assert!(!ring.push(message("too-large", "123456")));
    }

    #[test]
    fn email_metadata_shares_message_count_and_byte_bounds() {
        let mut ring = BoundedRing::new(RingConfig {
            max_messages: 1,
            max_bytes: 128,
            ttl: Duration::from_secs(60),
        });
        assert!(
            ring.push_with_email_metadata(message("1", "a"), Some(json!({ "subject": "first" })),)
        );
        assert!(
            ring.push_with_email_metadata(message("2", "b"), Some(json!({ "subject": "second" })),)
        );
        let retained = ring.read(None, None, 10);
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].envelope.message_id, "2");
        assert_eq!(retained[0].email, Some(json!({ "subject": "second" })));

        let oversized = json!({ "subject": "x".repeat(256) });
        assert!(!ring.can_retain(1, Some(&oversized)));
        assert!(!ring.push_with_email_metadata(message("3", "c"), Some(oversized)));
        let retained = ring.read(None, None, 10);
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].envelope.message_id, "2");
        assert_eq!(retained[0].email, Some(json!({ "subject": "second" })));
    }

    #[test]
    fn email_metadata_byte_pressure_evicts_oldest_first() {
        let mut ring = BoundedRing::new(RingConfig {
            max_messages: 10,
            max_bytes: 64,
            ttl: Duration::from_secs(60),
        });
        assert!(ring.push_with_email_metadata(message("1", "a"), Some(json!({ "s": "1" }))));
        assert!(ring.push_with_email_metadata(message("2", "b"), Some(json!({ "s": "2" }))));
        assert!(
            ring.push_with_email_metadata(message("3", "c"), Some(json!({ "s": "x".repeat(40) })))
        );
        let retained = ring.read(None, None, 10);
        assert_eq!(
            retained
                .iter()
                .map(|view| view.envelope.message_id.as_str())
                .collect::<Vec<_>>(),
            ["2", "3"]
        );
        assert!(ring.stats().bytes <= 64);
    }

    #[test]
    fn prunes_by_ttl() {
        let mut ring = BoundedRing::new(RingConfig {
            max_messages: 10,
            max_bytes: 100,
            ttl: Duration::from_millis(5),
        });
        ring.push_with_email_metadata(message("1", "a"), Some(json!({ "subject": "ttl" })));
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(ring.stats().messages, 1);
        assert!(ring.read(None, None, 10).is_empty());
        assert_eq!(ring.stats().messages, 0);
        assert_eq!(ring.stats().bytes, 0);
    }

    #[test]
    fn read_supports_conversation_and_cursor() {
        let mut ring = BoundedRing::new(RingConfig::default());
        ring.push(message("1", "a"));
        let mut second = message("2", "b");
        second.envelope.conversation_id = "conv-2".into();
        ring.push(second);
        assert_eq!(ring.read(Some("conv-1"), None, 10).len(), 1);
        assert_eq!(ring.read(None, Some("1"), 10)[0].envelope.message_id, "2");
        assert_eq!(ring.conversations().len(), 2);
    }
}
