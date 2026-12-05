//! Wire model for the documented X API v2 DM endpoints.
//!
//! Field names and shapes come from the official documentation for
//! `GET /2/dm_events`, `GET /2/dm_conversations/{id}/dm_events`,
//! `GET /2/dm_conversations/with/{participant_id}/dm_events`,
//! `POST /2/dm_conversations/with/{participant_id}/messages`, and
//! `POST /2/dm_conversations/{dm_conversation_id}/messages`.
//!
//! Bodies live in [`SecretBytes`] only. Nothing in this module is written to
//! disk.

use std::fmt;

use emo_core::{
    EmoError, EmoResult, Envelope, InboundMessage, MessageKind, SecretBytes, now_unix_ms,
};
use serde::Deserialize;

/// One DM event as returned by the read endpoints.
#[derive(Clone, Deserialize)]
pub struct DmEvent {
    pub id: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub dm_conversation_id: Option<String>,
    #[serde(default)]
    pub event_type: Option<String>,
    #[serde(default)]
    pub sender_id: Option<String>,
    #[serde(default)]
    pub participant_ids: Vec<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub attachments: Vec<DmAttachment>,
}

#[derive(Clone, Deserialize)]
pub struct DmAttachment {
    #[serde(default)]
    pub media_id: Option<String>,
    #[serde(default)]
    pub media_key: Option<String>,
    #[serde(default)]
    pub attachment_id: Option<String>,
}

impl fmt::Debug for DmAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmAttachment")
            .field("media_id", &self.media_id)
            .field("media_key", &"<redacted>")
            .field("attachment_id", &self.attachment_id)
            .finish()
    }
}

impl fmt::Debug for DmEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmEvent")
            .field("id", &self.id)
            .field("created_at", &self.created_at)
            .field("dm_conversation_id", &self.dm_conversation_id)
            .field("event_type", &self.event_type)
            .field("sender_id", &self.sender_id)
            .field("participant_ids", &self.participant_ids)
            .field("text", &self.text.as_ref().map(|_| "<redacted>"))
            .field(
                "attachments",
                &self
                    .attachments
                    .iter()
                    .map(|_| "<redacted>")
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DmMeta {
    #[serde(default)]
    pub next_token: Option<String>,
    #[serde(default)]
    pub previous_token: Option<String>,
    #[serde(default)]
    pub result_count: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DmEventPage {
    #[serde(default)]
    pub data: Vec<DmEvent>,
    #[serde(default)]
    pub meta: DmMeta,
}

/// The `201` body of the two send endpoints.
#[derive(Debug, Clone, Deserialize)]
pub struct DmSendResponse {
    pub dm_conversation_id: String,
    pub dm_event_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DmSendEnvelope {
    #[serde(default)]
    pub data: Option<DmSendResponse>,
}

/// The `event_type` values documented for the DM event endpoints.
pub const EVENT_TYPE_MESSAGE_CREATE: &str = "MessageCreate";
pub const EVENT_TYPE_PARTICIPANTS_JOIN: &str = "ParticipantsJoin";
pub const EVENT_TYPE_PARTICIPANTS_LEAVE: &str = "ParticipantsLeave";

/// The one-to-one and conversation send targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendTarget {
    /// `POST /2/dm_conversations/with/{participant_id}/messages`
    Participant(String),
    /// `POST /2/dm_conversations/{dm_conversation_id}/messages`
    Conversation(String),
}

impl SendTarget {
    /// Human-readable target for the confirmation prompt. It shows only the
    /// numeric identifier X already exposes; no name is fetched and no
    /// display name is invented.
    pub fn display(&self) -> String {
        match self {
            Self::Participant(id) => format!("X direct message to participant {id}"),
            Self::Conversation(id) => format!("X direct message in conversation {id}"),
        }
    }

    /// The path segment used by the send endpoints, validated against the
    /// documented formats.
    pub fn path_segment(&self) -> &str {
        match self {
            Self::Participant(id) | Self::Conversation(id) => id,
        }
    }
}

/// Parse the emo conversation id into a documented X send target.
///
/// emo addresses X conversations explicitly so a raw identifier can never be
/// routed to the wrong endpoint:
///
/// - `user:<participant_id>` -> `POST .../with/{participant_id}/messages`
/// - `conversation:<dm_conversation_id>` ->
///   `POST .../{dm_conversation_id}/messages`
///
/// Group conversations are addressed through the same `conversation:` prefix
/// because X uses one conversation id space for one-to-one and group DMs.
/// Creating a new group is not enabled.
pub fn parse_target(conversation_id: &str) -> EmoResult<SendTarget, EmoError> {
    let (kind, id) = conversation_id.split_once(':').ok_or_else(|| {
        EmoError::InvalidInput("X conversation id must start with user: or conversation:".into())
    })?;
    if id.is_empty() || id.contains(':') {
        return Err(EmoError::InvalidInput(
            "X conversation id has an invalid destination".into(),
        ));
    }
    match kind {
        "user" => {
            if !is_numeric_id(id) {
                return Err(EmoError::InvalidInput(
                    "X participant id must be numeric".into(),
                ));
            }
            Ok(SendTarget::Participant(id.to_owned()))
        }
        "conversation" => {
            if !is_valid_conversation_id(id) {
                return Err(EmoError::InvalidInput(
                    "X conversation id has an invalid format".into(),
                ));
            }
            Ok(SendTarget::Conversation(id.to_owned()))
        }
        _ => Err(EmoError::InvalidInput(
            "X conversation id must start with user: or conversation:".into(),
        )),
    }
}

/// The documented `participant_id` format: 1-19 digits.
pub fn is_numeric_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 19 && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// The documented `dm_conversation_id` format: 15-19 digits, or two
/// 1-19 digit groups separated by a hyphen.
pub fn is_valid_conversation_id(value: &str) -> bool {
    if value.contains('-') {
        let mut parts = value.split('-');
        let left = parts.next().unwrap_or_default();
        let right = parts.next().unwrap_or_default();
        return parts.next().is_none() && is_numeric_id(left) && is_numeric_id(right);
    }
    is_numeric_id(value) && value.len() >= 15
}

/// Hash a DM body for reconciliation without keeping the body.
///
/// The same helper is used for a prepared body and for an inbound event
/// text, so the two hashes can be compared without storing either body.
pub fn hash_text(text: &str) -> String {
    emo_core::hash_bytes(text.as_bytes())
}

/// Convert one documented DM event into an inbound emo message.
///
/// Only `MessageCreate` events carry a body. Participant join/leave events
/// are conversation metadata, not messages, so they are dropped.
pub fn into_inbound(event: DmEvent, authenticated_user_id: Option<&str>) -> Option<InboundMessage> {
    if event.event_type.as_deref() != Some(EVENT_TYPE_MESSAGE_CREATE) {
        return None;
    }
    let conversation_id = event.dm_conversation_id.clone().unwrap_or_default();
    if conversation_id.is_empty() {
        return None;
    }
    let sender = event.sender_id.clone().unwrap_or_default();
    if sender.is_empty() {
        return None;
    }
    // The authenticated user's own events are not inbound messages.
    if let Some(own) = authenticated_user_id
        && own == sender
    {
        return None;
    }
    let text = event.text.unwrap_or_default();
    let kind = if text.is_empty() {
        MessageKind::Unsupported
    } else {
        MessageKind::Text
    };
    // Consume the String's allocation into SecretBytes instead of cloning the
    // plaintext into a second buffer.
    let body = SecretBytes::new(text.into_bytes());
    let mut envelope = Envelope::new(
        "x",
        conversation_id,
        event.id.clone(),
        &sender,
        kind,
        body.len(),
        None,
        Vec::new(),
    );
    if let Some(created_at) = event.created_at.as_deref()
        && let Some(timestamp) = parse_created_at(created_at)
    {
        envelope.timestamp = timestamp;
    } else {
        envelope.timestamp = now_unix_ms();
    }
    let inbound = InboundMessage {
        envelope,
        body,
        attachments: Vec::new(),
    };
    inbound.validate().ok()?;
    Some(inbound)
}

/// Parse the documented `created_at` timestamp.
///
/// The documented shape is an ISO 8601 instant. emo does not pull in a
/// date-time crate for a single field, so the common `YYYY-MM-DDTHH:MM:SS`
/// form is parsed directly and anything else falls back to "now".
fn parse_created_at(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: i64 = value.get(5..7)?.parse().ok()?;
    let day: i64 = value.get(8..10)?.parse().ok()?;
    let hour: i64 = value.get(11..13)?.parse().ok()?;
    let minute: i64 = value.get(14..16)?.parse().ok()?;
    let second: i64 = value.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3_600 + minute * 60 + second) * 1_000)
}

/// Days since the Unix epoch for a proleptic Gregorian civil date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_require_an_explicit_kind() {
        assert_eq!(
            parse_target("user:12345").unwrap(),
            SendTarget::Participant("12345".into())
        );
        assert_eq!(
            parse_target("conversation:123456789012345").unwrap(),
            SendTarget::Conversation("123456789012345".into())
        );
        assert!(parse_target("12345").is_err());
        assert!(parse_target("group:12345").is_err());
        assert!(parse_target("user:").is_err());
        assert!(parse_target("user:a:b").is_err());
        assert!(parse_target("user:abc").is_err());
    }

    #[test]
    fn conversation_ids_follow_the_documented_formats() {
        assert!(is_valid_conversation_id("123456789012345"));
        assert!(is_valid_conversation_id("1234567890123456789"));
        assert!(is_valid_conversation_id("123-456"));
        assert!(!is_valid_conversation_id("12345"));
        assert!(!is_valid_conversation_id("123-"));
        assert!(!is_valid_conversation_id("-456"));
        assert!(!is_valid_conversation_id("1-2-3"));
        assert!(!is_valid_conversation_id("12345678901234567890"));
    }

    #[test]
    fn debug_output_redacts_bodies_and_attachment_keys() {
        let attachment = DmAttachment {
            media_id: Some("media-1".into()),
            media_key: Some("private-media-key".into()),
            attachment_id: None,
        };
        let rendered = format!("{attachment:?}");
        assert!(!rendered.contains("private-media-key"));
        assert!(rendered.contains("<redacted>"));

        let event = DmEvent {
            id: "3".into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("4".into()),
            participant_ids: vec!["4".into()],
            text: Some("private-message-body".into()),
            attachments: vec![attachment],
        };
        let rendered = format!("{event:?}");
        assert!(!rendered.contains("private-message-body"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn only_message_create_events_become_inbound_messages() {
        let join = DmEvent {
            id: "1".into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_PARTICIPANTS_JOIN.into()),
            sender_id: Some("2".into()),
            participant_ids: vec![],
            text: None,
            attachments: vec![],
        };
        assert!(into_inbound(join, None).is_none());

        let message = DmEvent {
            id: "3".into(),
            created_at: Some("2026-12-06T01:02:03Z".into()),
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("4".into()),
            participant_ids: vec!["4".into()],
            text: Some("hello".into()),
            attachments: vec![],
        };
        let inbound = into_inbound(message, None).unwrap();
        assert_eq!(inbound.envelope.source, "x");
        assert_eq!(inbound.envelope.conversation_id, "123456789012345");
        assert_eq!(inbound.envelope.message_id, "3");
        assert_eq!(inbound.envelope.size, 5);
        assert!(!inbound.envelope.sender_hash.is_empty());
        assert_eq!(inbound.body.as_bytes(), b"hello");
    }

    #[test]
    fn the_authenticated_users_own_events_are_not_inbound() {
        let event = DmEvent {
            id: "3".into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("4".into()),
            participant_ids: vec![],
            text: Some("mine".into()),
            attachments: vec![],
        };
        assert!(into_inbound(event, Some("4")).is_none());
    }

    #[test]
    fn created_at_is_parsed_into_milliseconds() {
        assert_eq!(parse_created_at("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_created_at("2026-12-06T01:02:03Z"),
            Some(1_795_046_523_000)
        );
        assert_eq!(parse_created_at("not-a-time"), None);
    }
}
