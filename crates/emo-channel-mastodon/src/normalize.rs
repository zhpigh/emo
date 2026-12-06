use std::fmt;

use emo_core::EmoError;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::config::valid_account_id;

pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_NOTIFICATION_ID_BYTES: usize = 128;
const MAX_HTML_TAG_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusVisibility {
    Public,
    Unlisted,
    Private,
    Direct,
}

impl StatusVisibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Unlisted => "unlisted",
            Self::Private => "private",
            Self::Direct => "direct",
        }
    }
}

/// Typed notification references plus a zeroizing plaintext body. Debug output
/// deliberately omits all plaintext and instance URLs.
#[derive(Clone, PartialEq, Eq)]
pub struct MastodonNotification {
    pub id: String,
    pub status_id: String,
    pub account_id: String,
    pub body: Zeroizing<String>,
    pub reply_to: Option<String>,
    pub mentions: Vec<String>,
    pub created_at_ms: i64,
}

impl fmt::Debug for MastodonNotification {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MastodonNotification")
            .field("id", &self.id)
            .field("status_id", &self.status_id)
            .field("account_id", &self.account_id)
            .field("body_len", &self.body.len())
            .field("reply_to", &self.reply_to)
            .field("mentions", &self.mentions)
            .field("created_at_ms", &self.created_at_ms)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationPage {
    pub notifications: Vec<MastodonNotification>,
    /// Server-provided exclusive backward pagination cursor from the official
    /// `Link: ...; rel="next"` header. emo never interprets notification ids.
    pub next_max_id: Option<String>,
}

fn bounded_id(value: &str) -> Option<String> {
    (!value.is_empty()
        && value.len() <= MAX_NOTIFICATION_ID_BYTES
        && value.bytes().any(|byte| byte.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')))
    .then(|| value.to_owned())
}

fn message_reference(account_id: &str, status_id: &str) -> String {
    format!("mention:{account_id}:{status_id}")
}

/// Parse only official `mention` notifications. Anything malformed, filtered,
/// non-mention, or without a text status is ignored rather than guessed at.
pub fn parse_notification(value: &Value) -> Option<MastodonNotification> {
    if value.get("type").and_then(Value::as_str)? != "mention" {
        return None;
    }
    let id = bounded_id(value.get("id")?.as_str()?)?;
    let status = value.get("status")?;
    let status_id = bounded_id(status.get("id")?.as_str()?)?;
    let account_id = bounded_id(value.pointer("/account/id")?.as_str()?)?;
    if !valid_account_id(&account_id) {
        return None;
    }
    let content = status.get("content")?.as_str()?;
    if content.len() > MAX_TEXT_BYTES * 8 {
        return None;
    }
    let text = html_to_text(content)?;
    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        return None;
    }
    let reply_to = match status.get("in_reply_to_id") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let parent = bounded_id(value.as_str()?)?;
            Some(message_reference(&account_id, &parent))
        }
    };
    let mentions = status
        .get("mentions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|mention| mention.get("id").and_then(Value::as_str))
        .filter_map(bounded_id)
        .filter(|id| valid_account_id(id))
        .take(128)
        .collect();
    let created_at_ms = parse_datetime_ms(value.get("created_at")?.as_str()?)?;
    Some(MastodonNotification {
        id,
        status_id,
        account_id,
        body: Zeroizing::new(text),
        reply_to,
        mentions,
        created_at_ms,
    })
}

pub fn parse_notifications_response(value: &Value) -> Result<NotificationPage, EmoError> {
    let notifications = value
        .as_array()
        .ok_or_else(|| EmoError::Channel("invalid Mastodon notification response".into()))?
        .iter()
        .filter_map(parse_notification)
        .take(80)
        .collect();
    Ok(NotificationPage {
        notifications,
        next_max_id: None,
    })
}

/// Convert Mastodon's documented HTML-encoded status content to bounded plain
/// text without fetching links or interpreting markup. Only `<p>`, `<div>`, and
/// `<br>` receive structural treatment; tags are discarded while their text is
/// retained. Malformed, mismatched, or unterminated tags fail closed. This is a
/// conservative text bridge, not an HTML renderer.
pub fn html_to_text(html: &str) -> Option<String> {
    if html.len() > MAX_TEXT_BYTES * 8 {
        return None;
    }
    let bytes = html.as_bytes();
    let mut output = String::with_capacity(html.len().min(MAX_TEXT_BYTES));
    let mut open_tags = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'<' => {
                let end = html[index + 1..].find('>')? + index + 1;
                let tag = &html[index + 1..end];
                let (closing, tag_body) = match tag.strip_prefix('/') {
                    Some(body) => (true, body),
                    None => (false, tag),
                };
                let tag_body = tag_body.trim();
                let self_closing = tag_body.ends_with('/');
                if closing && self_closing {
                    return None;
                }
                let tag_body = if self_closing {
                    tag_body.strip_suffix('/')?.trim_end()
                } else {
                    tag_body
                };
                let mut parts = tag_body.split_whitespace();
                let name = parts.next()?.to_ascii_lowercase();
                if !valid_html_tag_name(&name) || (closing && parts.next().is_some()) {
                    return None;
                }
                if closing {
                    if open_tags.pop().as_deref() != Some(name.as_str()) {
                        return None;
                    }
                } else {
                    if name == "br" || matches!(name.as_str(), "p" | "div") {
                        push_newline(&mut output)?;
                    }
                    if !self_closing && !is_void_html_tag(&name) {
                        if open_tags.len() >= MAX_HTML_TAG_DEPTH {
                            return None;
                        }
                        open_tags.push(name);
                    }
                }
                index = end + 1;
            }
            byte => {
                let width = if byte < 0x80 {
                    1
                } else if byte & 0xe0 == 0xc0 {
                    2
                } else if byte & 0xf0 == 0xe0 {
                    3
                } else if byte & 0xf8 == 0xf0 {
                    4
                } else {
                    return None;
                };
                let end = index.checked_add(width)?;
                let character = html.get(index..end)?.chars().next()?;
                if character == '&' {
                    let semicolon = html[index..].find(';')?;
                    if semicolon > 32 {
                        return None;
                    }
                    let entity = &html[index..=index + semicolon];
                    let decoded = match entity {
                        "&amp;" => Some("&"),
                        "&lt;" => Some("<"),
                        "&gt;" => Some(">"),
                        "&quot;" => Some("\""),
                        "&#39;" => Some("'"),
                        "&nbsp;" => Some(" "),
                        _ => None,
                    };
                    if let Some(decoded) = decoded {
                        output.push_str(decoded);
                        if output.len() > MAX_TEXT_BYTES {
                            return None;
                        }
                        index += entity.len();
                        continue;
                    }
                }
                if character.is_control() && character != '\n' && character != '\t' {
                    return None;
                }
                output.push(character);
                if output.len() > MAX_TEXT_BYTES {
                    return None;
                }
                index = end;
            }
        }
    }
    if !open_tags.is_empty() {
        return None;
    }
    while output.ends_with('\n') {
        output.pop();
    }
    Some(output)
}

fn valid_html_tag_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(byte) if byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':'))
}

fn is_void_html_tag(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn push_newline(output: &mut String) -> Option<()> {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    (output.len() <= MAX_TEXT_BYTES).then_some(())
}

fn parse_datetime_ms(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() != 24
        || !value.is_ascii()
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'.'
        || bytes[23] != b'Z'
    {
        return None;
    }
    let days = days_from_civil(
        value[0..4].parse().ok()?,
        value[5..7].parse().ok()?,
        value[8..10].parse().ok()?,
    )?;
    let hours: i64 = value[11..13].parse().ok()?;
    let minutes: i64 = value[14..16].parse().ok()?;
    let seconds: i64 = value[17..19].parse().ok()?;
    if hours > 23 || minutes > 59 || seconds > 60 || value[20..23].parse::<u16>().ok()? > 999 {
        return None;
    }
    days.checked_mul(86_400_000)?
        .checked_add(hours * 3_600_000)?
        .checked_add(minutes * 60_000)?
        .checked_add(seconds * 1_000)
        .and_then(|milliseconds| {
            milliseconds.checked_add(i64::from(value[20..23].parse::<u16>().ok()?))
        })
}

fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&day) {
        return None;
    }
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mention_normalization_uses_references_and_bounded_plaintext() {
        let value = json!({
            "id": "42",
            "type": "mention",
            "created_at": "2026-12-06T12:34:56.000Z",
            "account": {"id": "7"},
            "status": {
                "id": "99",
                "content": "<p>Hello &amp; welcome</p><p>Second line<br>third</p>",
                "in_reply_to_id": "98",
                "mentions": [{"id": "8"}]
            }
        });
        let notification = parse_notification(&value).unwrap();
        assert_eq!(
            notification.body.as_str(),
            "Hello & welcome\nSecond line\nthird"
        );
        assert_eq!(notification.reply_to.as_deref(), Some("mention:7:98"));
        assert_eq!(notification.mentions, ["8"]);
        assert!(!format!("{notification:?}").contains("Hello"));
    }

    #[test]
    fn non_mention_and_malformed_notifications_are_not_guessed() {
        assert!(parse_notification(&json!({"type": "follow"})).is_none());
        assert!(parse_notification(&json!({"type": "mention", "id": "1"})).is_none());
        let mut value = json!({
            "id": "1", "type": "mention", "created_at": "2026-12-06T12:34:56.000Z",
            "account": {"id": "7"}, "status": {"id": "9", "content": "<p>x</p>"}
        });
        value["status"]["id"] = json!("../../escape");
        assert!(parse_notification(&value).is_none());
    }

    #[test]
    fn html_conversion_is_bounded_and_does_not_fetch_links() {
        assert_eq!(html_to_text("<p>Hello</p>").unwrap(), "Hello");
        assert_eq!(html_to_text("a<br>b").unwrap(), "a\nb");
        assert_eq!(html_to_text("a<br/>b").unwrap(), "a\nb");
        assert_eq!(html_to_text("<br><p>Hello</p><br>").unwrap(), "Hello");
        assert_eq!(
            html_to_text("<p>Hello <a href=\"https://example.test\">world</a></p>").unwrap(),
            "Hello world"
        );
        assert_eq!(
            html_to_text("<img src=\"ignored\">caption").unwrap(),
            "caption"
        );
        assert_eq!(html_to_text("&lt;script&gt;").unwrap(), "<script>");
        let maximum_text = "x".repeat(MAX_TEXT_BYTES);
        assert_eq!(
            html_to_text(&format!("<p>{maximum_text}</p>")).as_deref(),
            Some(maximum_text.as_str())
        );
        assert!(html_to_text(&format!("<p>{}</p>", "x".repeat(MAX_TEXT_BYTES + 1))).is_none());
        assert!(html_to_text(&"x".repeat(MAX_TEXT_BYTES * 8 + 1)).is_none());
        let maximum_entities = "&amp;".repeat(MAX_TEXT_BYTES);
        assert_eq!(
            html_to_text(&maximum_entities).unwrap().len(),
            MAX_TEXT_BYTES
        );
        assert!(html_to_text(&"&amp;".repeat(MAX_TEXT_BYTES + 1)).is_none());
        assert!(html_to_text("<p>unterminated").is_none());
        assert!(html_to_text("<p>mismatched</div>").is_none());
        assert!(html_to_text("<a href=\"https://example.test\">unterminated").is_none());
        assert!(html_to_text("<p><div>too deep</p></div>").is_none());
        let deeply_nested = format!(
            "{}text{}",
            "<span>".repeat(MAX_HTML_TAG_DEPTH + 1),
            "</span>".repeat(MAX_HTML_TAG_DEPTH + 1)
        );
        assert!(html_to_text(&deeply_nested).is_none());
    }

    #[test]
    fn timestamp_parser_handles_utc_dates_and_rejects_malformed_values() {
        assert_eq!(
            parse_datetime_ms("2026-12-06T12:34:56.000Z"),
            Some(1_796_560_496_000)
        );
        for value in [
            "",
            "not-a-date",
            "2026-13-06T12:34:56.000Z",
            "2026-02-30T12:34:56.000Z",
            "2026-12-06 12:34:56.000Z",
            "2026-12-06T12:34:56.000Z\n",
        ] {
            assert!(parse_datetime_ms(value).is_none());
        }
    }
}
