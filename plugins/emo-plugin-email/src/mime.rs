//! RFC 5322 & MIME message parsing and formatting (in-memory only, zero disk I/O).

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use zeroize::Zeroizing;

use crate::discovery::is_valid_email_address;

pub const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_REFERENCE_IDS: usize = 32;

#[derive(Clone)]
pub struct ParsedEmail {
    pub from: Zeroizing<String>,
    pub to: Vec<Zeroizing<String>>,
    pub cc: Vec<Zeroizing<String>>,
    pub subject: Zeroizing<String>,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub text: Zeroizing<String>,
}

impl std::fmt::Debug for ParsedEmail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedEmail")
            .field("from", &"<redacted>")
            .field("subject", &"<redacted>")
            .field("message_id", &self.message_id)
            .field("text_len", &self.text.len())
            .finish()
    }
}

/// Parse an RFC 5322 raw email payload into metadata and plain-text body.
pub fn parse_raw_email(raw: &[u8], fallback_id: &str) -> Option<ParsedEmail> {
    let (header_bytes, body_bytes) = split_headers_body(raw)?;
    let headers = parse_headers(header_bytes);

    let from_raw = headers.get("from")?;
    let from = extract_first_address(from_raw)?;
    if !is_valid_email_address(&from) {
        return None;
    }

    let to = headers
        .get("to")
        .map(|v| extract_all_addresses(v))
        .unwrap_or_default();
    let cc = headers
        .get("cc")
        .map(|v| extract_all_addresses(v))
        .unwrap_or_default();
    let subject = headers.get("subject").cloned().unwrap_or_default();
    let message_id = headers
        .get("message-id")
        .and_then(|v| parse_message_ids(v).into_iter().next())
        .unwrap_or_else(|| fallback_id.to_owned());
    let in_reply_to = headers
        .get("in-reply-to")
        .and_then(|v| parse_message_ids(v).into_iter().next());
    let references = headers
        .get("references")
        .map(|v| parse_message_ids(v))
        .unwrap_or_default();

    let content_type = headers
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("text/plain; charset=utf-8");
    let transfer_encoding = headers
        .get("content-transfer-encoding")
        .map(String::as_str)
        .unwrap_or("7bit");

    let text = extract_plain_text(content_type, transfer_encoding, body_bytes)?;
    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() || trimmed.len() > MAX_BODY_BYTES {
        return None;
    }

    Some(ParsedEmail {
        from: Zeroizing::new(from.to_ascii_lowercase()),
        to,
        cc,
        subject: Zeroizing::new(subject),
        message_id,
        in_reply_to,
        references,
        text: Zeroizing::new(trimmed),
    })
}

fn split_headers_body(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((&raw[..pos], &raw[pos + 4..]));
    }
    if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        return Some((&raw[..pos], &raw[pos + 2..]));
    }
    None
}

fn parse_headers(header_bytes: &[u8]) -> HashMap<String, String> {
    let raw_str = String::from_utf8_lossy(header_bytes);
    let mut unfolded: Vec<String> = Vec::new();
    for line in raw_str.lines() {
        let line = line.trim_end_matches('\r');
        if (line.starts_with(' ') || line.starts_with('\t')) && !unfolded.is_empty() {
            if let Some(last) = unfolded.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else if !line.is_empty() {
            unfolded.push(line.to_owned());
        }
    }

    let mut map = HashMap::new();
    for entry in unfolded {
        if let Some((name, val)) = entry.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            map.entry(key).or_insert_with(|| val.trim().to_owned());
        }
    }
    map
}

fn extract_first_address(header_val: &str) -> Option<String> {
    let first = header_val.split(',').next()?.trim();
    if let Some((_, rest)) = first.rsplit_once('<')
        && let Some((addr, _)) = rest.split_once('>')
    {
        return Some(addr.trim().to_owned());
    }
    Some(first.to_owned())
}

fn extract_all_addresses(header_val: &str) -> Vec<Zeroizing<String>> {
    let mut out = Vec::new();
    for segment in header_val.split(',').take(32) {
        let trimmed = segment.trim();
        let raw = if let Some((_, rest)) = trimmed.rsplit_once('<')
            && let Some((addr, _)) = rest.split_once('>')
        {
            addr.trim()
        } else {
            trimmed
        };
        if is_valid_email_address(raw) {
            out.push(Zeroizing::new(raw.to_ascii_lowercase()));
        }
    }
    out
}

pub fn parse_message_ids(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('>') else {
            break;
        };
        let candidate = rest[..end].trim();
        if !candidate.is_empty()
            && candidate.len() <= 256
            && candidate
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'<' && b != b'>')
        {
            out.push(candidate.to_owned());
            if out.len() >= MAX_REFERENCE_IDS {
                break;
            }
        }
        rest = &rest[end + 1..];
    }
    out
}

fn extract_plain_text(content_type: &str, transfer_encoding: &str, body: &[u8]) -> Option<String> {
    let ct_lower = content_type.to_ascii_lowercase();
    if ct_lower.starts_with("multipart/") {
        let boundary = extract_param(content_type, "boundary")?;
        let delimiter = format!("--{boundary}");
        let body_str = String::from_utf8_lossy(body);
        for part in body_str.split(&delimiter).skip(1) {
            if part.starts_with("--") {
                break;
            }
            let part = part.trim_start_matches("\r\n").trim_start_matches('\n');
            if let Some((ph, pb)) = split_headers_body(part.as_bytes()) {
                let pheaders = parse_headers(ph);
                let pct = pheaders
                    .get("content-type")
                    .map(String::as_str)
                    .unwrap_or("text/plain");
                let pte = pheaders
                    .get("content-transfer-encoding")
                    .map(String::as_str)
                    .unwrap_or("7bit");
                let pct_lower = pct.to_ascii_lowercase();
                if (pct_lower.starts_with("text/plain") || pct_lower.starts_with("multipart/"))
                    && let Some(found) = extract_plain_text(pct, pte, pb)
                {
                    return Some(found);
                }
            }
        }
        return None;
    }

    if !ct_lower.starts_with("text/plain") {
        return None;
    }

    let decoded = decode_transfer_encoding(transfer_encoding, body)?;
    Some(String::from_utf8_lossy(&decoded).into_owned())
}

fn extract_param(header: &str, param_name: &str) -> Option<String> {
    for segment in header.split(';').skip(1) {
        if let Some((k, v)) = segment.split_once('=')
            && k.trim().eq_ignore_ascii_case(param_name)
        {
            return Some(v.trim().trim_matches('"').to_owned());
        }
    }
    None
}

fn decode_transfer_encoding(encoding: &str, body: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let cleaned: Vec<u8> = body
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&cleaned)
                .ok()?;
            if decoded.len() > MAX_BODY_BYTES {
                return None;
            }
            Some(Zeroizing::new(decoded))
        }
        "quoted-printable" => decode_quoted_printable(body, MAX_BODY_BYTES),
        _ => {
            if body.len() > MAX_BODY_BYTES {
                return None;
            }
            Some(Zeroizing::new(body.to_vec()))
        }
    }
}

fn decode_quoted_printable(input: &[u8], max_bytes: usize) -> Option<Zeroizing<Vec<u8>>> {
    let mut out = Zeroizing::new(Vec::with_capacity(input.len()));
    let mut i = 0;
    while i < input.len() {
        if input[i] != b'=' {
            out.push(input[i]);
            i += 1;
        } else if i + 1 < input.len() && input[i + 1] == b'\n' {
            i += 2;
        } else if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
            i += 3;
        } else if i + 2 < input.len() {
            let hi = hex_nibble(input[i + 1])?;
            let lo = hex_nibble(input[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            return None;
        }
        if out.len() > max_bytes {
            return None;
        }
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
        .take(512)
        .collect()
}

pub fn generate_message_id(from_address: &str, seq: u64) -> String {
    let domain = from_address
        .split_once('@')
        .map(|(_, d)| d)
        .unwrap_or("emo.local");
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("emo-{now_ns}-{seq}@{domain}")
}

/// Build an RFC 5322 plain-text UTF-8 message ready for SMTP `DATA` with
/// RFC 5321 dot-stuffing applied (single recipient convenience wrapper).
pub fn format_rfc5322_message(
    from: &str,
    to: &str,
    subject: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    references: &[String],
    body_text: &str,
) -> Result<Zeroizing<Vec<u8>>, String> {
    format_rfc5322_message_multi(
        from,
        &[to.to_owned()],
        &[],
        subject,
        message_id,
        in_reply_to,
        references,
        body_text,
    )
}

/// Build an RFC 5322 plain-text UTF-8 message supporting single/multiple `To`
/// and optional `Cc` recipients with RFC 5321 dot-stuffing applied.
#[allow(clippy::too_many_arguments)]
pub fn format_rfc5322_message_multi(
    from: &str,
    to: &[String],
    cc: &[String],
    subject: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    references: &[String],
    body_text: &str,
) -> Result<Zeroizing<Vec<u8>>, String> {
    if !is_valid_email_address(from) || to.is_empty() {
        return Err("email sender or recipient address is invalid".to_owned());
    }
    for addr in to.iter().chain(cc.iter()) {
        if !is_valid_email_address(addr) {
            return Err("email recipient address is invalid".to_owned());
        }
    }
    if body_text.is_empty() || body_text.len() > MAX_BODY_BYTES {
        return Err("email body is empty or exceeds size limit".to_owned());
    }

    let safe_subject = sanitize_header_value(subject);
    let safe_msg_id = sanitize_header_value(message_id);
    let to_header = to
        .iter()
        .map(|a| format!("<{a}>"))
        .collect::<Vec<_>>()
        .join(", ");

    let mut out = Zeroizing::new(Vec::with_capacity(body_text.len() + 512));
    out.extend_from_slice(format!("From: <{from}>\r\n").as_bytes());
    out.extend_from_slice(format!("To: {to_header}\r\n").as_bytes());
    if !cc.is_empty() {
        let cc_header = cc
            .iter()
            .map(|a| format!("<{a}>"))
            .collect::<Vec<_>>()
            .join(", ");
        out.extend_from_slice(format!("Cc: {cc_header}\r\n").as_bytes());
    }
    out.extend_from_slice(format!("Subject: {safe_subject}\r\n").as_bytes());
    out.extend_from_slice(format!("Message-ID: <{safe_msg_id}>\r\n").as_bytes());
    if let Some(reply_id) = in_reply_to {
        let safe_reply = sanitize_header_value(reply_id);
        out.extend_from_slice(format!("In-Reply-To: <{safe_reply}>\r\n").as_bytes());
    }
    if !references.is_empty() {
        let refs_joined: String = references
            .iter()
            .take(MAX_REFERENCE_IDS)
            .map(|r| format!("<{}>", sanitize_header_value(r)))
            .collect::<Vec<_>>()
            .join(" ");
        out.extend_from_slice(format!("References: {refs_joined}\r\n").as_bytes());
    }
    out.extend_from_slice(b"MIME-Version: 1.0\r\n");
    out.extend_from_slice(b"Content-Type: text/plain; charset=utf-8\r\n");
    out.extend_from_slice(b"Content-Transfer-Encoding: 8bit\r\n");
    out.extend_from_slice(b"\r\n");

    // Normalize line endings to CRLF and dot-stuff leading '.' per RFC 5321 §4.5.2.
    for line in body_text.replace("\r\n", "\n").split('\n') {
        if line.starts_with('.') {
            out.push(b'.');
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multipart_and_encoded_plain_text() {
        let raw = concat!(
            "From: Alice <alice@example.com>\r\n",
            "To: bob@gmail.com\r\n",
            "Subject: Project Update\r\n",
            "Message-ID: <msg-001@example.com>\r\n",
            "Content-Type: multipart/alternative; boundary=\"b123\"\r\n",
            "\r\n",
            "--b123\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "Hello=20World!\r\n",
            "--b123\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>Hello World!</p>\r\n",
            "--b123--\r\n"
        );
        let parsed = parse_raw_email(raw.as_bytes(), "uid-1").unwrap();
        assert_eq!(parsed.from.as_str(), "alice@example.com");
        assert_eq!(parsed.subject.as_str(), "Project Update");
        assert_eq!(parsed.message_id, "msg-001@example.com");
        assert_eq!(parsed.text.as_str(), "Hello World!");
        assert!(!format!("{parsed:?}").contains("alice@example.com"));
        assert!(!format!("{parsed:?}").contains("Hello World!"));
    }

    #[test]
    fn dot_stuffs_outbound_smtp_body_and_strips_header_crlf() {
        let msg = format_rfc5322_message(
            "bot@gmail.com",
            "alice@example.com",
            "Re: Hi\r\nBcc: evil@attacker.test",
            "id-1@gmail.com",
            Some("orig@example.com"),
            &["orig@example.com".into()],
            "line 1\n.dot line\nend",
        )
        .unwrap();
        let text = String::from_utf8(msg.to_vec()).unwrap();
        assert!(!text.contains("\r\nBcc: evil@attacker.test"));
        assert!(text.contains("\r\n..dot line\r\n"));
        assert!(text.contains("In-Reply-To: <orig@example.com>\r\n"));
    }
}
