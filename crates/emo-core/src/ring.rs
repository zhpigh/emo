use std::collections::{BTreeMap, HashSet, VecDeque};

use emo_proto::{ConversationSummary, Envelope};
use zeroize::Zeroizing;

use crate::security::sha256_hex;

pub const DEFAULT_MAX_MESSAGES: usize = 2048;
pub const DEFAULT_MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_DEDUP_DIGESTS: usize = 4096;

/// One in-memory message entry. Message body is wrapped in `Zeroizing` and never
/// serialized to disk.
pub struct RingEntry {
    pub seq: u64,
    pub envelope: Envelope,
    pub text: Zeroizing<String>,
}

pub struct RingBuffer {
    entries: VecDeque<RingEntry>,
    total_bytes: usize,
    max_messages: usize,
    max_bytes: usize,
    next_seq: u64,
    dedup_order: VecDeque<String>,
    dedup_set: HashSet<String>,
}

impl Default for RingBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_MESSAGES, DEFAULT_MAX_BYTES)
    }
}

impl RingBuffer {
    pub fn new(max_messages: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            total_bytes: 0,
            max_messages: max_messages.max(1),
            max_bytes: max_bytes.max(1024),
            next_seq: 1,
            dedup_order: VecDeque::new(),
            dedup_set: HashSet::new(),
        }
    }

    /// Push a validated inbound message into the bounded in-memory ring.
    /// Returns `Some(seq)` if accepted, or `None` if deduplicated.
    pub fn push(&mut self, envelope: Envelope, text: String) -> Option<u64> {
        let dedup_key = sha256_hex(
            format!(
                "{}\0{}\0{}",
                envelope.source, envelope.conversation_id, envelope.message_id
            )
            .as_bytes(),
        );
        if self.dedup_set.contains(&dedup_key) {
            return None;
        }
        self.dedup_set.insert(dedup_key.clone());
        self.dedup_order.push_back(dedup_key);
        while self.dedup_order.len() > MAX_DEDUP_DIGESTS {
            if let Some(old) = self.dedup_order.pop_front() {
                self.dedup_set.remove(&old);
            }
        }

        let text_len = text.len();
        let seq = self.next_seq;
        self.next_seq += 1;

        self.entries.push_back(RingEntry {
            seq,
            envelope,
            text: Zeroizing::new(text),
        });
        self.total_bytes += text_len;

        while self.entries.len() > self.max_messages
            || (self.total_bytes > self.max_bytes && self.entries.len() > 1)
        {
            if let Some(evicted) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.text.len());
            }
        }
        Some(seq)
    }

    pub fn latest_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn read(
        &self,
        channel: Option<&str>,
        conversation_id: Option<&str>,
        since_seq: Option<u64>,
        limit: Option<usize>,
    ) -> Vec<&RingEntry> {
        let min_seq = since_seq.unwrap_or(0);
        let limit = limit.unwrap_or(100).min(500);
        let mut matched: Vec<&RingEntry> = self
            .entries
            .iter()
            .filter(|e| e.seq > min_seq)
            .filter(|e| channel.is_none_or(|c| e.envelope.source == c))
            .filter(|e| conversation_id.is_none_or(|cid| e.envelope.conversation_id == cid))
            .collect();
        if matched.len() > limit {
            let start = matched.len() - limit;
            matched.drain(0..start);
        }
        matched
    }

    pub fn conversations(&self, channel: Option<&str>) -> Vec<ConversationSummary> {
        let mut map: BTreeMap<(String, String), ConversationSummary> = BTreeMap::new();
        for entry in &self.entries {
            if let Some(ch) = channel
                && entry.envelope.source != ch
            {
                continue;
            }
            let key = (
                entry.envelope.source.clone(),
                entry.envelope.conversation_id.clone(),
            );
            map.entry(key)
                .and_modify(|s| {
                    s.last_message_id = entry.envelope.message_id.clone();
                    s.last_timestamp_ms = entry.envelope.timestamp_ms;
                    s.last_seq = entry.seq;
                    s.message_count += 1;
                })
                .or_insert_with(|| ConversationSummary {
                    channel: entry.envelope.source.clone(),
                    conversation_id: entry.envelope.conversation_id.clone(),
                    last_message_id: entry.envelope.message_id.clone(),
                    last_timestamp_ms: entry.envelope.timestamp_ms,
                    last_seq: entry.seq,
                    message_count: 1,
                });
        }
        map.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use emo_proto::MessageKind;

    use super::*;

    fn mk_env(id: &str, size: usize) -> Envelope {
        Envelope {
            source: "loopback".into(),
            conversation_id: "conv_1".into(),
            message_id: id.into(),
            timestamp_ms: 1000,
            sender_hash: "s1".into(),
            kind: MessageKind::Text,
            size,
            reply_to: None,
            mentions: vec![],
        }
    }

    #[test]
    fn ring_buffer_deduplicates_and_evicts_by_bound() {
        let mut ring = RingBuffer::new(2, 4096);
        assert_eq!(ring.push(mk_env("m1", 5), "hello".into()), Some(1));
        assert_eq!(ring.push(mk_env("m1", 5), "hello".into()), None);
        assert_eq!(ring.push(mk_env("m2", 5), "world".into()), Some(2));
        assert_eq!(ring.push(mk_env("m3", 5), "third".into()), Some(3));
        assert_eq!(ring.len(), 2);
        let msgs = ring.read(None, None, None, None);
        assert_eq!(msgs[0].envelope.message_id, "m2");
        assert_eq!(msgs[1].envelope.message_id, "m3");
    }
}
