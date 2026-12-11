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
    pub from_name: Option<String>,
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
    let (from_display, from_email) = parse_sender_display_and_email(from_raw);
    let from = from_email.or_else(|| extract_first_address(from_raw))?;
    if !is_valid_email_address(&from) {
        return None;
    }
    let from_name = (!from_display.is_empty() && from_display != "Unknown").then_some(from_display);

    let to = headers
        .get("to")
        .map(|v| extract_all_addresses(v))
        .unwrap_or_default();
    let cc = headers
        .get("cc")
        .map(|v| extract_all_addresses(v))
        .unwrap_or_default();
    let subject = headers
        .get("subject")
        .map(|s| decode_rfc2047_header(s))
        .unwrap_or_default();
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
    let trimmed = clean_email_body(&text);
    if trimmed.is_empty() || trimmed.len() > MAX_BODY_BYTES {
        return None;
    }

    Some(ParsedEmail {
        from: Zeroizing::new(from.to_ascii_lowercase()),
        from_name,
        to,
        cc,
        subject: Zeroizing::new(subject),
        message_id,
        in_reply_to,
        references,
        text: Zeroizing::new(trimmed),
    })
}

/// Decode RFC 2047 encoded-words (`=?charset?B?...?=` and `=?charset?Q?...?=`) in an email
/// header (e.g. `From` display name or `Subject`), collapsing linear whitespace between
/// adjacent encoded-words per RFC 2047 §6.2.
pub fn decode_rfc2047_header(raw: &str) -> String {
    if !raw.contains("=?") {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut prev_was_encoded = false;

    while let Some(start) = rest.find("=?") {
        let before = &rest[..start];
        if let Some((decoded_word, consumed)) = try_decode_encoded_word(&rest[start..]) {
            if !(prev_was_encoded && before.bytes().all(|b| b == b' ' || b == b'\t')) {
                out.push_str(before);
            }
            out.push_str(&decoded_word);
            rest = &rest[start + consumed..];
            prev_was_encoded = true;
        } else {
            out.push_str(&rest[..start + 2]);
            rest = &rest[start + 2..];
            prev_was_encoded = false;
        }
    }
    out.push_str(rest);
    out
}

fn try_decode_encoded_word(s: &str) -> Option<(String, usize)> {
    let after_open = s.strip_prefix("=?")?;
    let q1 = after_open.find('?')?;
    let charset = &after_open[..q1];
    if charset.is_empty() || charset.len() > 40 || charset.chars().any(char::is_whitespace) {
        return None;
    }
    let after_cs = &after_open[q1 + 1..];
    let q2 = after_cs.find('?')?;
    let encoding = &after_cs[..q2];
    if encoding.len() != 1 {
        return None;
    }
    let after_enc = &after_cs[q2 + 1..];
    let end = after_enc.find("?=")?;
    let encoded_text = &after_enc[..end];
    if encoded_text.chars().any(char::is_whitespace) {
        return None;
    }

    let bytes = match encoding.as_bytes()[0].to_ascii_uppercase() {
        b'B' => base64::engine::general_purpose::STANDARD
            .decode(encoded_text.as_bytes())
            .ok()?,
        b'Q' => decode_rfc2047_q(encoded_text.as_bytes())?,
        _ => return None,
    };

    let base_charset = charset.split('*').next().unwrap_or(charset);
    let decoded = decode_bytes_with_charset(base_charset, &bytes);

    let total_consumed = 2 + q1 + 1 + q2 + 1 + end + 2;
    Some((decoded, total_consumed))
}

fn decode_bytes_with_charset(charset: &str, bytes: &[u8]) -> String {
    let trimmed = charset
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .split('*')
        .next()
        .unwrap_or("")
        .trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("utf-8")
        || trimmed.eq_ignore_ascii_case("utf8")
        || trimmed.eq_ignore_ascii_case("us-ascii")
        || trimmed.eq_ignore_ascii_case("ascii")
    {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    if let Some(enc) = encoding_rs::Encoding::for_label(trimmed.as_bytes()) {
        let (cow, _, _) = enc.decode(bytes);
        return cow.into_owned();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn extract_charset_param(content_type: &str) -> &str {
    for part in content_type.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("charset")
        {
            return v.trim().trim_matches('"').trim_matches('\'');
        }
    }
    "utf-8"
}

fn decode_rfc2047_q(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' if i + 2 < input.len() => {
                let hi = hex_nibble(input[i + 1])?;
                let lo = hex_nibble(input[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'=' => return None,
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(out)
}

/// Normalize an email display name: decode RFC 2047, strip invisible/preheader chars,
/// unescape quoted-pair escapes (`\"`, `\\`), strip matching outer quotes (`"..."` / `'...'`),
/// decode HTML entities, and collapse whitespace so names match Apple Mail.app cleanly.
pub fn clean_display_name(raw: &str) -> String {
    let decoded = decode_html_entities(&decode_rfc2047_header(raw));
    let mut s = strip_invisible_email_chars(&decoded).trim().to_owned();
    loop {
        let prev_len = s.len();
        if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
            || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
        {
            s = s[1..s.len() - 1].trim().to_owned();
        }
        if s.len() == prev_len {
            break;
        }
    }
    // Unescape RFC 5322 quoted-pairs (`\"` -> `"`, `\\` -> `\`)
    let mut unescaped = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && matches!(next, '"' | '\\')
        {
            unescaped.push(next);
            chars.next();
            continue;
        }
        unescaped.push(c);
    }
    // Strip any stray outer quotes remaining after unescaping and normalize internal spaces.
    let stripped = unescaped.trim().trim_matches(['"', '\'']).trim();
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parse an RFC 5322 `From:` / Mail.app `sender` header into `(clean_display_name, Option<lowercase_email>)`.
/// Handles RFC 2047 encoded words, quoted display names, `"Name <addr>"`, `"addr (Name)"`, and bare addresses.
pub fn parse_sender_display_and_email(raw: &str) -> (String, Option<String>) {
    let decoded_full = if raw.contains("=?") && !raw.contains('<') {
        decode_rfc2047_header(raw)
    } else {
        raw.to_owned()
    };
    let trimmed = decoded_full.trim();
    if trimmed.is_empty() {
        return ("Unknown".to_owned(), None);
    }

    if let (Some(lt), Some(gt)) = (trimmed.rfind('<'), trimmed.rfind('>'))
        && gt > lt + 1
    {
        let addr = trimmed[lt + 1..gt].trim().to_ascii_lowercase();
        let name_part = clean_display_name(&trimmed[..lt]);
        let email = is_valid_email_address(&addr).then_some(addr.clone());
        let display = if !name_part.is_empty() && !name_part.eq_ignore_ascii_case(&addr) {
            name_part
        } else if let Some(ref e) = email {
            e.split('@').next().unwrap_or(e).to_owned()
        } else {
            clean_display_name(trimmed)
        };
        return (display, email);
    }

    // Handle `alice@example.com (Alice Smith)` RFC 5322 comment form
    if let (Some(lp), Some(rp)) = (trimmed.find('('), trimmed.rfind(')'))
        && rp > lp + 1
    {
        let addr_candidate = trimmed[..lp]
            .trim()
            .trim_matches(['<', '>'])
            .to_ascii_lowercase();
        if is_valid_email_address(&addr_candidate) {
            let comment_name = clean_display_name(&trimmed[lp + 1..rp]);
            let display = if !comment_name.is_empty() {
                comment_name
            } else {
                addr_candidate
                    .split('@')
                    .next()
                    .unwrap_or(&addr_candidate)
                    .to_owned()
            };
            return (display, Some(addr_candidate));
        }
    }

    let cleaned = trimmed.trim_matches(['"', '\'', '<', '>']).trim();
    let lower = cleaned.to_ascii_lowercase();
    if is_valid_email_address(&lower) {
        let display = lower.split('@').next().unwrap_or(&lower).to_owned();
        return (display, Some(lower));
    }
    let display = clean_display_name(cleaned);
    let final_display = if display.is_empty() {
        "Unknown".to_owned()
    } else {
        display
    };
    (final_display, None)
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
        let mut html_fallback: Option<String> = None;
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
                    && !clean_email_body(&found).is_empty()
                {
                    return Some(found);
                } else if pct_lower.starts_with("text/html")
                    && html_fallback.is_none()
                    && let Some(found) = extract_plain_text(pct, pte, pb)
                    && !clean_email_body(&found).is_empty()
                {
                    html_fallback = Some(found);
                }
            }
        }
        return html_fallback;
    }

    if !ct_lower.starts_with("text/plain") && !ct_lower.starts_with("text/html") {
        return None;
    }

    let decoded = decode_transfer_encoding(transfer_encoding, body)?;
    let charset = extract_charset_param(content_type);
    let raw_text = decode_bytes_with_charset(charset, &decoded);
    if ct_lower.starts_with("text/html") {
        Some(clean_email_body(&raw_text))
    } else {
        Some(raw_text)
    }
}

/// Strip noisy HTML tags, `<style>`/`<script>`/`<head>` blocks, hidden preheader
/// elements, Apple Mail object-replacement chars (`\u{fffc}`), invisible filler
/// Unicode, and excessive blank lines so email bodies read cleanly in chat bubbles
/// (strictly in-memory, zero disk I/O).
pub fn clean_email_body(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let text = if looks_like_html(raw) {
        strip_html_to_text(raw)
    } else {
        decode_html_entities(raw)
    };
    let without_invisibles = strip_invisible_email_chars(&text);
    collapse_email_whitespace(&without_invisibles)
}

fn looks_like_html(s: &str) -> bool {
    if !s.contains('<') || !s.contains('>') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    [
        "<html",
        "<body",
        "<head",
        "<style",
        "<script",
        "<div",
        "<p>",
        "<p ",
        "</p>",
        "<br",
        "<table",
        "<tr",
        "<td",
        "<span",
        "<a ",
        "<!doctype",
        "<!--",
        "<img",
        "<meta",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn strip_html_to_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_BODY_BYTES));
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &input[i..];

            // 1. HTML / MSO comments `<!-- ... -->`
            if rest.starts_with("<!--") {
                if let Some(end) = rest.find("-->") {
                    i += end + 3;
                    continue;
                }
                break;
            }

            // 2. Skip `<!DOCTYPE ...>` declarations
            if rest.len() >= 2
                && bytes[i + 1] == b'!'
                && let Some(gt) = rest.find('>')
            {
                i += gt + 1;
                continue;
            }

            // 3. Parse standard HTML tag
            if let Some((tag_name, attrs, is_closing, consumed)) = parse_html_tag(rest) {
                if !is_closing {
                    // Drop entire `<style>`, `<script>`, `<head>`, `<title>`, `<noscript>` blocks.
                    if matches!(
                        tag_name.as_str(),
                        "style" | "script" | "head" | "title" | "noscript" | "svg"
                    ) {
                        let after = &input[i + consumed..];
                        if let Some(close_end) = find_closing_tag_end(after, &tag_name) {
                            i += consumed + close_end;
                            continue;
                        }
                        i += consumed;
                        continue;
                    }

                    // Drop hidden preheader elements (`display:none`, `visibility:hidden`, `mso-hide:all`, `max-height:0`).
                    if is_hidden_preheader_attrs(attrs)
                        && matches!(tag_name.as_str(), "div" | "span" | "p" | "table" | "td")
                    {
                        let after = &input[i + consumed..];
                        if let Some(close_end) = find_closing_tag_end(after, &tag_name)
                            && close_end <= 4096
                        {
                            i += consumed + close_end;
                            continue;
                        }
                    }

                    match tag_name.as_str() {
                        "br" | "hr" => out.push('\n'),
                        "p" | "div" | "tr" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                        | "blockquote" | "table" | "section" | "article" | "header" | "footer" => {
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                        "td" | "th" if !out.is_empty() && !out.ends_with(['\n', ' ']) => {
                            out.push(' ');
                        }
                        _ => {}
                    }
                } else {
                    match tag_name.as_str() {
                        "p" | "div" | "tr" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                        | "blockquote" | "table" | "section" | "article"
                            if !out.ends_with('\n') =>
                        {
                            out.push('\n');
                        }
                        _ => {}
                    }
                }
                i += consumed;
                continue;
            }
        }

        let rest = &input[i..];
        let first_len = rest.chars().next().map_or(1, char::len_utf8);
        let next_lt = rest[first_len..]
            .find('<')
            .map(|p| p + first_len)
            .unwrap_or(rest.len());
        out.push_str(&decode_html_entities(&rest[..next_lt]));
        i += next_lt;
    }

    out
}

fn parse_html_tag(s: &str) -> Option<(String, &str, bool, usize)> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'<' {
        return None;
    }
    let mut idx = 1;
    let is_closing = if bytes[idx] == b'/' {
        idx += 1;
        true
    } else {
        false
    };
    if idx >= bytes.len() || !bytes[idx].is_ascii_alphabetic() {
        return None;
    }
    let name_start = idx;
    while idx < bytes.len()
        && (bytes[idx].is_ascii_alphanumeric()
            || bytes[idx] == b'-'
            || bytes[idx] == b'_'
            || bytes[idx] == b':')
    {
        idx += 1;
    }
    let name = s[name_start..idx].to_ascii_lowercase();
    // Preserve `<https://...>` / `<mailto:...>` autolinks as readable text.
    if name.starts_with("http:") || name.starts_with("https:") || name.starts_with("mailto:") {
        return None;
    }
    if idx >= bytes.len() {
        return None;
    }
    let delim = bytes[idx];
    if !delim.is_ascii_whitespace() && delim != b'>' && delim != b'/' {
        return None;
    }
    let attrs_start = idx;
    let mut quote: Option<u8> = None;
    let max_scan = bytes.len().min(4096);
    while idx < max_scan {
        let b = bytes[idx];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            let attrs = s[attrs_start..idx].trim().trim_end_matches('/').trim();
            return Some((name, attrs, is_closing, idx + 1));
        } else if b == b'<' {
            return None;
        }
        idx += 1;
    }
    None
}

fn find_closing_tag_end(s: &str, tag_name: &str) -> Option<usize> {
    let needle = format!("</{tag_name}");
    let lower = s.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let after_name = pos + needle.len();
        if let Some(gt_rel) = lower[after_name..].find('>') {
            let between = &lower[after_name..after_name + gt_rel];
            if between.bytes().all(|b| b.is_ascii_whitespace()) {
                return Some(after_name + gt_rel + 1);
            }
        }
        search_from = after_name;
    }
    None
}

fn is_hidden_preheader_attrs(attrs: &str) -> bool {
    if attrs.is_empty() {
        return false;
    }
    let compact: String = attrs
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    compact.contains("display:none")
        || compact.contains("visibility:hidden")
        || compact.contains("mso-hide:all")
        || compact.contains("opacity:0;")
        || compact.contains("opacity:0\"")
        || compact.contains("max-height:0")
}

/// Decode common named and numeric HTML entities (`&nbsp;`, `&amp;`, `&lt;`, `&gt;`,
/// `&quot;`, `&#39;`, `&apos;`, `&mdash;`, `&hellip;`, `&#NNN;`, `&#xHHH;`).
pub fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some((decoded, consumed)) = try_decode_html_entity(&input[i..])
        {
            out.push_str(&decoded);
            i += consumed;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn try_decode_html_entity(s: &str) -> Option<(String, usize)> {
    let rest = s.strip_prefix('&')?;
    let semi = rest.find(';')?;
    if semi == 0 || semi > 12 {
        return None;
    }
    let entity = &rest[..semi];
    let consumed = 1 + semi + 1;
    let decoded = match entity {
        "amp" => "&".to_owned(),
        "lt" => "<".to_owned(),
        "gt" => ">".to_owned(),
        "quot" => "\"".to_owned(),
        "apos" => "'".to_owned(),
        "nbsp" => " ".to_owned(),
        "copy" => "©".to_owned(),
        "reg" => "®".to_owned(),
        "trade" => "™".to_owned(),
        "mdash" => "—".to_owned(),
        "ndash" => "–".to_owned(),
        "hellip" => "…".to_owned(),
        "zwnj" | "zwj" | "shy" | "lrm" | "rlm" => String::new(),
        _ if entity.starts_with('#') => {
            let num = &entity[1..];
            let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                num.parse::<u32>().ok()?
            };
            let ch = char::from_u32(code)?;
            ch.to_string()
        }
        _ => return None,
    };
    Some((decoded, consumed))
}

pub(crate) fn strip_invisible_email_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            // Apple Mail inline-attachment placeholder & hidden HTML email preheader padding
            '\u{fffc}' | '\u{00ad}' | '\u{034f}' | '\u{200b}' | '\u{200c}' | '\u{200d}'
            | '\u{200e}' | '\u{200f}' | '\u{2060}' | '\u{feff}' | '\u{2800}' => {}
            // Non-breaking & exotic Unicode spaces -> ASCII space
            '\u{00a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => {
                out.push(' ');
            }
            // Unicode line/paragraph separators -> newline
            '\u{2028}' | '\u{2029}' => out.push('\n'),
            other => out.push(other),
        }
    }
    out
}

fn collapse_email_whitespace(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;

    for raw_line in normalized.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !lines.is_empty() && blank_run == 0 {
                lines.push(String::new());
                blank_run += 1;
            }
            continue;
        }
        blank_run = 0;
        // Collapse excessive horizontal whitespace runs inside a line (e.g. HTML table padding).
        let mut clean_line = String::with_capacity(trimmed.len());
        let mut space_run = 0usize;
        for ch in trimmed.chars() {
            if ch == ' ' || ch == '\t' {
                space_run += 1;
                if space_run == 1 {
                    clean_line.push(' ');
                }
            } else {
                space_run = 0;
                clean_line.push(ch);
            }
        }
        lines.push(clean_line);
    }

    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let joined = lines.join("\n");
    if joined.len() <= MAX_BODY_BYTES {
        joined
    } else {
        let mut end = MAX_BODY_BYTES;
        while end > 0 && !joined.is_char_boundary(end) {
            end -= 1;
        }
        joined[..end].trim_end().to_owned()
    }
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
        assert_eq!(parsed.from_name.as_deref(), Some("Alice"));
        assert_eq!(parsed.subject.as_str(), "Project Update");
        assert_eq!(parsed.message_id, "msg-001@example.com");
        assert_eq!(parsed.text.as_str(), "Hello World!");
        assert!(!format!("{parsed:?}").contains("alice@example.com"));
        assert!(!format!("{parsed:?}").contains("Hello World!"));
    }

    #[test]
    fn decodes_rfc2047_and_normalizes_display_names() {
        // Base64 UTF-8 Chinese name inside quotes
        let (name, email) =
            parse_sender_display_and_email("\"=?UTF-8?B?5byg5LiJ?=\" <zhangsan@corp.cn>");
        assert_eq!(name, "张三");
        assert_eq!(email.as_deref(), Some("zhangsan@corp.cn"));

        // Q-encoded adjacent words (whitespace between adjacent encoded words collapsed)
        let (name2, email2) = parse_sender_display_and_email(
            "=?UTF-8?Q?Alice?= =?UTF-8?Q?_Smith?= <alice@example.com>",
        );
        assert_eq!(name2, "Alice Smith");
        assert_eq!(email2.as_deref(), Some("alice@example.com"));

        // Quoted display name with escaped quotes
        let (name3, email3) =
            parse_sender_display_and_email("\"\\\"Bob\\\" Jones\" <bob@example.com>");
        assert_eq!(name3, "Bob\" Jones");
        assert_eq!(email3.as_deref(), Some("bob@example.com"));

        // Comment form
        let (name4, email4) = parse_sender_display_and_email("carol@example.com (Carol Lin)");
        assert_eq!(name4, "Carol Lin");
        assert_eq!(email4.as_deref(), Some("carol@example.com"));

        // RFC 2047 subject decoding
        assert_eq!(
            decode_rfc2047_header("=?UTF-8?B?5ZGo5oql?= 2026"),
            "周报 2026"
        );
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

    #[test]
    fn strips_html_style_comments_hidden_preheaders_and_blank_lines() {
        let html = concat!(
            "<!DOCTYPE html><html><head><title>Ignored Title</title>",
            "<style type=\"text/css\">body { color: #333; .btn { padding: 8px; } }</style>",
            "</head><body>",
            "<!--[if mso]><table><tr><td>MSO noise</td></tr></table><![endif]-->",
            "<div style=\"display: none; max-height: 0; overflow: hidden;\">Hidden preheader &zwnj;&nbsp;&zwnj;</div>",
            "<p>Hello &amp; welcome!</p>\r\n\r\n\r\n",
            "<div>Line&nbsp;two<br/>Line three</div>",
            "<script>alert('ignore');</script>",
            "</body></html>"
        );
        let cleaned = clean_email_body(html);
        assert_eq!(cleaned, "Hello & welcome!\n\nLine two\nLine three");
        assert!(!cleaned.contains("color: #333"));
        assert!(!cleaned.contains("Hidden preheader"));
        assert!(!cleaned.contains("MSO noise"));
        assert!(!cleaned.contains("alert"));
    }

    #[test]
    fn cleans_apple_mail_object_replacement_nbsp_and_line_separators() {
        let apple_body = "\u{fffc} \n收据\n\n\u{00a0}\n\n\u{00a0}\n\u{200c}\u{034f}\nAPPLE\u{00a0}账户\nIP 地址： 103.116.72.119\u{2028}地点： Hong Kong\n\n\n\n底部";
        let cleaned = clean_email_body(apple_body);
        assert_eq!(
            cleaned,
            "收据\n\nAPPLE 账户\nIP 地址： 103.116.72.119\n地点： Hong Kong\n\n底部"
        );
        assert!(!cleaned.contains('\u{fffc}'));
        assert!(!cleaned.contains('\u{00a0}'));
        assert!(!cleaned.contains('\u{2028}'));
    }

    #[test]
    fn parses_html_only_email_cleanly_via_fallback() {
        let raw = concat!(
            "From: =?UTF-8*zh-CN?B?572R5piT5Zui?= <news@example.com>\r\n",
            "To: user@example.com\r\n",
            "Subject: =?UTF-8?B?5pyI5oql?=\r\n",
            "Message-ID: <html-only@example.com>\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<html><head><style>.x{color:red}</style></head>",
            "<body><p>你好，这是 HTML 邮件。</p><p>第二行 &lt;ok&gt;</p></body></html>"
        );
        let parsed = parse_raw_email(raw.as_bytes(), "uid-2").expect("html email parses");
        assert_eq!(parsed.from_name.as_deref(), Some("网易团"));
        assert_eq!(parsed.from.as_str(), "news@example.com");
        assert_eq!(parsed.subject.as_str(), "月报");
        assert_eq!(parsed.text.as_str(), "你好，这是 HTML 邮件。\n第二行 <ok>");
    }

    #[test]
    fn decodes_gbk_and_gb18030_rfc2047_and_body_without_mojibake() {
        // "周报" in GBK is [0xD6, 0xDC, 0xB1, 0xA8] -> base64 "1tyxqA=="
        assert_eq!(decode_rfc2047_header("=?GBK?B?1tyxqA==?="), "周报");
        assert_eq!(decode_rfc2047_header("=?GB18030?B?1tyxqA==?="), "周报");

        // "你好世界" in GBK is [0xC4, 0xE3, 0xBA, 0xC3, 0xCA, 0xC0, 0xBD, 0xE7]
        let mut raw = Vec::new();
        raw.extend_from_slice(b"From: =?GBK?B?1tyxqA==?= <gbk@example.com>\r\n");
        raw.extend_from_slice(b"To: user@example.com\r\n");
        raw.extend_from_slice(b"Subject: =?GB18030?B?1tyxqA==?= Q1\r\n");
        raw.extend_from_slice(b"Message-ID: <gbk-1@example.com>\r\n");
        raw.extend_from_slice(b"Content-Type: text/plain; charset=\"gb18030\"\r\n");
        raw.extend_from_slice(b"\r\n");
        raw.extend_from_slice(&[0xC4, 0xE3, 0xBA, 0xC3, 0xCA, 0xC0, 0xBD, 0xE7]);

        let parsed = parse_raw_email(&raw, "uid-gbk").expect("gb18030 email parses");
        assert_eq!(parsed.from_name.as_deref(), Some("周报"));
        assert_eq!(parsed.subject.as_str(), "周报 Q1");
        assert_eq!(parsed.text.as_str(), "你好世界");
    }
}
