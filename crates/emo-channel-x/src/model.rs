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
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::value::RawValue;
use zeroize::Zeroizing;

/// One DM event as returned by the read endpoints.
#[derive(Clone, Default, Deserialize)]
pub struct DmEvent {
    #[serde(default)]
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
    #[serde(default, deserialize_with = "deserialize_optional_secret_bytes")]
    pub text: Option<SecretBytes>,
    #[serde(default)]
    pub attachments: Vec<DmAttachment>,
}

#[derive(Clone, Deserialize)]
pub struct DmAttachment {
    #[serde(default)]
    pub media_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_secret_bytes")]
    pub media_key: Option<SecretBytes>,
    #[serde(default)]
    pub attachment_id: Option<String>,
}

/// Borrow the raw token from the response, not a decoded string. `serde_json`
/// otherwise uses non-zeroizing scratch space to unescape JSON strings.
fn deserialize_optional_secret_bytes<'de, D>(
    deserializer: D,
) -> Result<Option<SecretBytes>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<&RawValue>::deserialize(deserializer)?
        .map(|raw| {
            decode_secret_json_string(raw.get())
                .ok_or_else(|| D::Error::custom("invalid sensitive X string"))
        })
        .transpose()
}

fn decode_secret_json_string(raw: &str) -> Option<SecretBytes> {
    let encoded = raw.strip_prefix('"')?.strip_suffix('"')?;
    // Decoding never expands beyond the encoded length. Reserve once so no
    // partially decoded allocation can be freed during a reallocation.
    let mut decoded = Zeroizing::new(Vec::with_capacity(encoded.len()));
    let mut bytes = encoded.bytes();
    while let Some(byte) = bytes.next() {
        let byte = match byte {
            b'\\' => match bytes.next()? {
                byte @ (b'"' | b'\\' | b'/') => byte,
                b'b' => 0x08,
                b'f' => 0x0c,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'u' => {
                    let first = u32::from(decode_hex_quad(&mut bytes)?);
                    let codepoint = if (0xd800..=0xdbff).contains(&first) {
                        if bytes.next()? != b'\\' || bytes.next()? != b'u' {
                            return None;
                        }
                        let second = u32::from(decode_hex_quad(&mut bytes)?);
                        if !(0xdc00..=0xdfff).contains(&second) {
                            return None;
                        }
                        0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                    } else {
                        first
                    };
                    let mut utf8 = Zeroizing::new([0; 4]);
                    decoded.extend_from_slice(
                        char::from_u32(codepoint)?
                            .encode_utf8(utf8.as_mut_slice())
                            .as_bytes(),
                    );
                    continue;
                }
                _ => return None,
            },
            b'"' | 0..=0x1f => return None,
            byte => byte,
        };
        decoded.push(byte);
    }
    Some(SecretBytes::new(std::mem::take(&mut *decoded)))
}

fn decode_hex_quad(bytes: &mut std::str::Bytes<'_>) -> Option<u16> {
    (0..4).try_fold(0_u16, |value, _| {
        let digit = char::from(bytes.next()?).to_digit(16)? as u16;
        Some((value << 4) | digit)
    })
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

/// One page of documented DM events.
///
/// The documented `data` array is required. A response without it is not a DM
/// event page, so it fails closed at the page level instead of being read as
/// an empty page with no events. An item that cannot be decoded also rejects the
/// whole page: replacing it with a placeholder would discard its raw id and
/// could let neighboring ids advance the cursor past an unread event. Decodable
/// events keep their own explicit malformed-event classification.
#[derive(Debug, Clone, Default)]
pub struct DmEventPage {
    pub data: Vec<DmEvent>,
    pub meta: DmMeta,
}

impl<'de> Deserialize<'de> for DmEventPage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawPage {
            data: Vec<DmEvent>,
            #[serde(default)]
            meta: DmMeta,
        }

        // Deserialize each item directly into its typed representation. Going
        // through serde_json::Value would create ordinary plaintext allocations
        // for every body before the zeroizing model fields were built.
        let raw = RawPage::deserialize(deserializer)
            .map_err(|_| D::Error::custom("malformed DM event item"))?;
        Ok(Self {
            data: raw.data,
            meta: raw.meta,
        })
    }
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
pub fn parse_target(conversation_id: &str) -> EmoResult<SendTarget> {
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
    is_ascii_decimal_id(value)
}

/// The documented DM event id format: a nonempty ASCII-decimal string of at
/// most 19 digits.
///
/// Event ids are ordered numerically by the polling cursor, so an id outside
/// this format is malformed data rather than an unusual identifier. The rule
/// is kept separate from [`is_numeric_id`] so the event-id contract can be
/// audited on its own.
pub fn is_valid_event_id(value: &str) -> bool {
    is_ascii_decimal_id(value)
}

/// The shared rule behind both documented numeric identifier formats.
fn is_ascii_decimal_id(value: &str) -> bool {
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

/// The explicit disposition of one polled DM event.
#[derive(Debug)]
pub(crate) enum InboundDisposition {
    /// A valid inbound message from another participant.
    Message(Box<InboundMessage>),
    /// Conversation metadata or the authenticated user's own valid event.
    Ignored,
    /// An event with an unknown type or a `MessageCreate` without valid routing
    /// references or timestamp.
    Malformed,
}

/// Whether the event type is one this adapter can classify safely.
///
/// An absent or unknown type is not intentional metadata: ignoring it while
/// allowing its id to become a cursor boundary could permanently hide a future
/// or malformed event. Such pages fail closed instead.
pub(crate) fn event_type_is_recognized(event: &DmEvent) -> bool {
    matches!(
        event.event_type.as_deref(),
        Some(
            EVENT_TYPE_MESSAGE_CREATE
                | EVENT_TYPE_PARTICIPANTS_JOIN
                | EVENT_TYPE_PARTICIPANTS_LEAVE
        )
    )
}

/// Whether a `MessageCreate` lacks the references required to route it safely.
///
/// Non-message event types are not malformed; they are intentional metadata.
/// The poller uses this check before ambiguous-send reconciliation so malformed
/// data cannot consume a reconciliation match or silently discard later valid
/// events.
pub(crate) fn message_create_is_malformed(event: &DmEvent) -> bool {
    event.event_type.as_deref() == Some(EVENT_TYPE_MESSAGE_CREATE)
        && (!is_valid_event_id(&event.id)
            || !event
                .dm_conversation_id
                .as_deref()
                .is_some_and(is_valid_conversation_id)
            || !event.sender_id.as_deref().is_some_and(is_numeric_id)
            || event.participant_ids.is_empty()
            || event.participant_ids.iter().any(|id| !is_numeric_id(id))
            || event
                .created_at
                .as_deref()
                .is_some_and(|created_at| parse_created_at(created_at).is_none()))
}

/// Classify one documented DM event without retaining its body.
///
/// Only `MessageCreate` events carry a body. Participant join/leave events are
/// conversation metadata, and the authenticated user's own events are not
/// inbound, so both are ignored. A malformed `MessageCreate` is distinguished
/// so the poller can apply its explicit skip-and-continue policy.
pub(crate) fn classify_inbound(event: DmEvent, authenticated_user_id: &str) -> InboundDisposition {
    if !event_type_is_recognized(&event) {
        return InboundDisposition::Malformed;
    }
    if event.event_type.as_deref() != Some(EVENT_TYPE_MESSAGE_CREATE) {
        return InboundDisposition::Ignored;
    }
    if message_create_is_malformed(&event) {
        return InboundDisposition::Malformed;
    }
    let (Some(conversation_id), Some(sender)) = (
        event.dm_conversation_id.as_deref(),
        event.sender_id.as_deref(),
    ) else {
        return InboundDisposition::Malformed;
    };
    if authenticated_user_id == sender {
        return InboundDisposition::Ignored;
    }
    let body = event
        .text
        .unwrap_or_else(|| SecretBytes::new(Vec::<u8>::new()));
    let kind = if body.is_empty() {
        MessageKind::Unsupported
    } else {
        MessageKind::Text
    };
    // Inbound identities are canonical send targets. X uses one conversation
    // id space for direct and group DMs, so always use the conversation
    // endpoint rather than guessing whether a participant id is appropriate.
    let conversation_id = format!("conversation:{conversation_id}");
    let mut envelope = Envelope::new(
        "x",
        conversation_id,
        event.id.clone(),
        sender,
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
    match inbound.validate() {
        Ok(()) => InboundDisposition::Message(Box::new(inbound)),
        Err(_) => InboundDisposition::Malformed,
    }
}

/// Convert one documented DM event into an inbound emo message.
///
/// This convenience view maps both intentional ignores and malformed events to
/// `None`. Polling uses [`classify_inbound`] so malformed events are explicit.
pub fn into_inbound(event: DmEvent, authenticated_user_id: &str) -> Option<InboundMessage> {
    match classify_inbound(event, authenticated_user_id) {
        InboundDisposition::Message(message) => Some(*message),
        InboundDisposition::Ignored | InboundDisposition::Malformed => None,
    }
}

/// Parse the documented RFC 3339 `created_at` timestamp.
///
/// emo does not pull in a date-time crate for one field, so this parser accepts
/// the documented four-digit-year form with optional fractional seconds and
/// either `Z` or a numeric `±HH:MM` offset. Invalid dates, times, offsets, and
/// trailing data are rejected instead of being normalized into a false instant.
pub(crate) fn parse_created_at(value: &str) -> Option<i64> {
    if !value.is_ascii() || value.len() < 20 {
        return None;
    }
    let bytes = value.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_ascii_digits(bytes.get(0..4)?)?;
    let month = parse_ascii_digits(bytes.get(5..7)?)?;
    let day = parse_ascii_digits(bytes.get(8..10)?)?;
    let hour = parse_ascii_digits(bytes.get(11..13)?)?;
    let minute = parse_ascii_digits(bytes.get(14..16)?)?;
    let second = parse_ascii_digits(bytes.get(17..19)?)?;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    let mut index = 19;
    let mut millisecond = 0_i64;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let fraction_len = index - start;
        if !(1..=9).contains(&fraction_len) {
            return None;
        }
        for digit in bytes.get(start..start + 3.min(fraction_len))? {
            millisecond = millisecond * 10 + i64::from(*digit - b'0');
        }
        for _ in fraction_len..3 {
            millisecond *= 10;
        }
    }

    let offset_seconds = match bytes.get(index) {
        Some(b'Z' | b'z') if index + 1 == bytes.len() => 0_i64,
        Some(b'+' | b'-') => {
            if index + 6 != bytes.len() || bytes[index + 3] != b':' {
                return None;
            }
            let offset_hour = parse_ascii_digits(bytes.get(index + 1..index + 3)?)?;
            let offset_minute = parse_ascii_digits(bytes.get(index + 4..index + 6)?)?;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            let offset = offset_hour * 3_600 + offset_minute * 60;
            if bytes[index] == b'+' {
                offset
            } else {
                -offset
            }
        }
        _ => return None,
    };

    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds;
    Some(seconds * 1_000 + millisecond)
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    bytes.iter().try_fold(0_i64, |value, digit| {
        value.checked_mul(10)?.checked_add(i64::from(*digit - b'0'))
    })
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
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
    fn event_ids_follow_the_documented_numeric_format() {
        assert!(is_valid_event_id("0"));
        assert!(is_valid_event_id("1234567890123456789"));
        assert!(!is_valid_event_id(""));
        assert!(!is_valid_event_id("evt-1"));
        assert!(!is_valid_event_id("１２３"));
        assert!(!is_valid_event_id("12345678901234567890"));

        for id in ["evt-1", "", "12345678901234567890"] {
            let event = DmEvent {
                id: id.into(),
                created_at: None,
                dm_conversation_id: Some("123456789012345".into()),
                event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
                sender_id: Some("4".into()),
                participant_ids: vec!["4".into()],
                text: Some(SecretBytes::from_text("hello")),
                attachments: vec![],
            };
            assert!(message_create_is_malformed(&event));
            assert!(matches!(
                classify_inbound(event, "99"),
                InboundDisposition::Malformed
            ));
        }
    }

    #[test]
    fn event_pages_require_the_documented_data_array() {
        assert!(serde_json::from_str::<DmEventPage>("{}").is_err());
        assert!(serde_json::from_str::<DmEventPage>(r#"{"data":{}}"#).is_err());
        assert!(serde_json::from_str::<DmEventPage>(r#"{"data":[]}"#).is_ok());
    }

    #[test]
    fn event_pages_reject_undecodable_items_without_losing_their_ids() {
        for malformed in [
            serde_json::json!({ "id": 102 }),
            serde_json::json!(null),
            serde_json::json!({ "id": "101", "participant_ids": null }),
        ] {
            let error = serde_json::from_value::<DmEventPage>(serde_json::json!({
                "data": [
                    { "id": "103" },
                    malformed,
                    { "id": "100" }
                ],
                "meta": { "next_token": "OLDER" }
            }))
            .unwrap_err();
            assert!(error.to_string().contains("malformed DM event item"));
        }
    }

    #[test]
    fn decoded_message_data_is_held_in_secret_bytes() {
        let event: DmEvent = serde_json::from_str(
            r#"{
                "id": "103",
                "text": "private body",
                "attachments": [{
                    "media_id": "media-1",
                    "media_key": "private media key"
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(
            event.text.as_ref().map(SecretBytes::as_bytes),
            Some(b"private body".as_slice())
        );
        assert_eq!(
            event.attachments[0]
                .media_key
                .as_ref()
                .map(SecretBytes::as_bytes),
            Some(b"private media key".as_slice())
        );
    }

    #[test]
    fn escaped_sensitive_fields_decode_without_parser_scratch() {
        let event: DmEvent = serde_json::from_slice(
            r#"{
                "text": "éa😀\n\t\r\b\f\"\\\/",
                "attachments": [{"media_key":"key-1-\uD83D\uDE00"}, {"media_key":null}]
            }"#
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            event.text.as_ref().map(SecretBytes::as_bytes),
            Some("éa😀\n\t\r\u{8}\u{c}\"\\/".as_bytes())
        );
        assert_eq!(
            event.attachments[0]
                .media_key
                .as_ref()
                .map(SecretBytes::as_bytes),
            Some("key-1-😀".as_bytes())
        );
        assert!(event.attachments[1].media_key.is_none());
    }

    #[test]
    fn malformed_sensitive_strings_reject_the_page() {
        for value in [r#""\uD800""#, r#""\uDC00""#, r#""\uD800A""#, "42"] {
            let page = format!(r#"{{"data":[{{"text":{value}}}]}}"#);
            assert!(serde_json::from_str::<DmEventPage>(&page).is_err());
        }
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
            media_key: Some(SecretBytes::from_text("private-media-key")),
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
            text: Some(SecretBytes::from_text("private-message-body")),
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
        assert!(into_inbound(join, "99").is_none());

        let message = DmEvent {
            id: "3".into(),
            created_at: Some("2026-12-06T01:02:03Z".into()),
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("4".into()),
            participant_ids: vec!["4".into()],
            text: Some(SecretBytes::from_text("hello")),
            attachments: vec![],
        };
        let inbound = into_inbound(message, "99").unwrap();
        assert_eq!(inbound.envelope.source, "x");
        assert_eq!(
            inbound.envelope.conversation_id,
            "conversation:123456789012345"
        );
        assert_eq!(inbound.envelope.message_id, "3");
        assert_eq!(inbound.envelope.size, 5);
        assert!(!inbound.envelope.sender_hash.is_empty());
        assert_eq!(inbound.body.as_bytes(), b"hello");
    }

    #[test]
    fn inbound_targets_round_trip_for_direct_and_group_conversations() {
        for conversation_id in ["123456789012345", "123-456"] {
            let event = DmEvent {
                id: "3".into(),
                created_at: None,
                dm_conversation_id: Some(conversation_id.into()),
                event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
                sender_id: Some("4".into()),
                participant_ids: vec!["4".into(), "5".into()],
                text: Some(SecretBytes::from_text("hello")),
                attachments: vec![],
            };
            let inbound = into_inbound(event, "99").unwrap();
            assert_eq!(
                parse_target(&inbound.envelope.conversation_id).unwrap(),
                SendTarget::Conversation(conversation_id.into())
            );
        }
    }

    #[test]
    fn malformed_message_creates_are_distinct_from_intentional_ignores() {
        let missing_id: DmEvent = serde_json::from_str(
            r#"{
                "event_type": "MessageCreate",
                "dm_conversation_id": "123456789012345",
                "sender_id": "4",
                "participant_ids": ["4"],
                "text": "hello"
            }"#,
        )
        .unwrap();
        assert!(missing_id.id.is_empty());
        assert!(message_create_is_malformed(&missing_id));

        let mut malformed = DmEvent {
            id: "3".into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: None,
            participant_ids: vec!["4".into()],
            text: Some(SecretBytes::from_text("hello")),
            attachments: vec![],
        };
        assert!(matches!(
            classify_inbound(malformed.clone(), "99"),
            InboundDisposition::Malformed
        ));
        assert!(message_create_is_malformed(&malformed));

        malformed.sender_id = Some("4".into());
        malformed.dm_conversation_id = Some("12345".into());
        assert!(matches!(
            classify_inbound(malformed.clone(), "99"),
            InboundDisposition::Malformed
        ));

        malformed.dm_conversation_id = Some("123456789012345".into());
        malformed.participant_ids.clear();
        assert!(matches!(
            classify_inbound(malformed, "99"),
            InboundDisposition::Malformed
        ));

        let join = DmEvent {
            id: "4".into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_PARTICIPANTS_JOIN.into()),
            sender_id: None,
            participant_ids: vec!["4".into()],
            text: None,
            attachments: vec![],
        };
        assert!(matches!(
            classify_inbound(join, "99"),
            InboundDisposition::Ignored
        ));
    }

    #[test]
    fn missing_or_unknown_event_types_are_malformed() {
        let mut event = DmEvent {
            id: "3".into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("4".into()),
            participant_ids: vec!["4".into()],
            text: Some(SecretBytes::from_text("hello")),
            attachments: vec![],
        };
        for event_type in [None, Some("FutureEventType".to_owned())] {
            event.event_type = event_type;
            assert!(!event_type_is_recognized(&event));
            assert!(matches!(
                classify_inbound(event.clone(), "99"),
                InboundDisposition::Malformed
            ));
        }
    }

    #[test]
    fn message_create_requires_every_participant_id_to_be_numeric() {
        let mut event = DmEvent {
            id: "3".into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("4".into()),
            participant_ids: vec!["4".into(), "5".into()],
            text: Some(SecretBytes::from_text("hello")),
            attachments: vec![],
        };
        assert!(!message_create_is_malformed(&event));

        for participant_ids in [
            vec!["not-numeric".to_owned()],
            vec!["4".to_owned(), "５".to_owned()],
            vec!["12345678901234567890".to_owned()],
            vec![],
        ] {
            event.participant_ids = participant_ids;
            assert!(message_create_is_malformed(&event));
            assert!(matches!(
                classify_inbound(event.clone(), "99"),
                InboundDisposition::Malformed
            ));
        }
    }

    #[test]
    fn the_authenticated_users_own_events_are_not_inbound() {
        let event = DmEvent {
            id: "3".into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("4".into()),
            participant_ids: vec!["4".into()],
            text: Some(SecretBytes::from_text("mine")),
            attachments: vec![],
        };
        assert!(into_inbound(event, "4").is_none());
    }

    #[test]
    fn created_at_is_parsed_into_milliseconds() {
        assert_eq!(parse_created_at("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_created_at("2026-12-06T01:02:03Z"),
            Some(1_796_518_923_000)
        );
        assert_eq!(parse_created_at("1970-01-01T00:00:00.123Z"), Some(123));
        assert_eq!(
            parse_created_at("1970-01-01T00:00:00.123456789Z"),
            Some(123)
        );
        assert_eq!(parse_created_at("1970-01-01T09:00:00+09:00"), Some(0));
        assert_eq!(parse_created_at("1969-12-31T19:00:00-05:00"), Some(0));
        assert_eq!(parse_created_at("not-a-time"), None);
    }

    #[test]
    fn created_at_rejects_invalid_calendar_and_timezone_values() {
        for value in [
            "2026-02-31T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:60:00Z",
            "2026-01-01T00:00:60Z",
            "2026-01-01T00:00:00+24:00",
            "2026-01-01T00:00:00+09:60",
            "2026-01-01T00:00:00.Z",
            "2026-01-01T00:00:00Ztrailing",
        ] {
            assert_eq!(parse_created_at(value), None, "{value}");
        }
    }

    #[test]
    fn message_create_with_invalid_created_at_is_malformed() {
        let event = DmEvent {
            id: "3".into(),
            created_at: Some("2026-02-31T00:00:00Z".into()),
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("4".into()),
            participant_ids: vec!["4".into()],
            text: Some(SecretBytes::from_text("hello")),
            attachments: vec![],
        };
        assert!(message_create_is_malformed(&event));
        assert!(matches!(
            classify_inbound(event, "99"),
            InboundDisposition::Malformed
        ));
    }
}
