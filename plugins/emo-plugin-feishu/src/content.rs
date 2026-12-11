//! Zero-dependency Feishu message content normalizer (strictly in-memory).
//!
//! Converts Feishu OpenAPI JSON payloads (`text`, `post`, `interactive`, `file`,
//! `image`, `audio`, `media`, `sticker`, etc.) and `lark-cli` XML/HTML-like
//! markup (`<p>`, `<div>`, `<br/>`, `<a href>`, `<file .../>`, `<img .../>`,
//! `<audio .../>`, `<media .../>`, `<sticker .../>`, `<at>`, `<card>`) into
//! crisp, human-readable plain text with zero raw tags and zero disk I/O.

use std::collections::HashMap;

use serde_json::Value;

/// Normalize raw Feishu message content (JSON or markup) into readable plain text.
pub fn normalize_feishu_content(raw: &str, msg_type: Option<&str>) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return media_fallback_label(msg_type).unwrap_or_default();
    }

    let extracted = if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        extract_from_json(&val, msg_type)
    } else {
        None
    };

    let source = match extracted {
        Some(text) if !text.trim().is_empty() => text,
        Some(_) => return media_fallback_label(msg_type).unwrap_or_default(),
        None => trimmed.to_owned(),
    };

    let normalized = normalize_markup(&source);
    if normalized.is_empty() {
        media_fallback_label(msg_type).unwrap_or_default()
    } else {
        normalized
    }
}

fn media_fallback_label(msg_type: Option<&str>) -> Option<String> {
    match msg_type.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("image" | "img") => Some("[图片]".to_owned()),
        Some("file") => Some("[文件]".to_owned()),
        Some("audio") => Some("[语音]".to_owned()),
        Some("media" | "video") => Some("[视频]".to_owned()),
        Some("sticker") => Some("[表情]".to_owned()),
        Some("share_chat") => Some("[群名片]".to_owned()),
        Some("share_user") => Some("[个人名片]".to_owned()),
        Some("merge_forward") => Some("[合并转发消息]".to_owned()),
        Some("interactive" | "card") => Some("[卡片消息]".to_owned()),
        _ => None,
    }
}

fn extract_from_json(val: &Value, msg_type: Option<&str>) -> Option<String> {
    let kind = msg_type.map(|s| s.trim().to_ascii_lowercase());

    // 1. Plain `{"text": "..."}` payload.
    if let Some(text) = val.get("text").and_then(Value::as_str)
        && !text.trim().is_empty()
    {
        return Some(text.to_owned());
    }

    // 2. Explicit media payloads (or inferred from keys).
    if matches!(kind.as_deref(), Some("file"))
        || (kind.is_none()
            && (val.get("file_name").is_some() || val.get("file_key").is_some())
            && val.get("image_key").is_none()
            && val.get("duration").is_none()
            && val.get("elements").is_none()
            && val.get("content").is_none())
    {
        let name = val
            .get("file_name")
            .or_else(|| val.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return Some(match name {
            Some(n) => format!("[文件: {n}]"),
            None => "[文件]".to_owned(),
        });
    }

    if matches!(kind.as_deref(), Some("audio"))
        || (kind.is_none() && val.get("file_key").is_some() && val.get("duration").is_some())
    {
        return Some("[语音]".to_owned());
    }

    if matches!(kind.as_deref(), Some("media" | "video")) {
        return Some("[视频]".to_owned());
    }

    if matches!(kind.as_deref(), Some("sticker")) {
        return Some("[表情]".to_owned());
    }

    if matches!(kind.as_deref(), Some("image" | "img"))
        || (kind.is_none()
            && val.get("image_key").is_some()
            && val.get("file_key").is_none()
            && val.get("content").is_none())
    {
        return Some("[图片]".to_owned());
    }

    if matches!(kind.as_deref(), Some("share_chat")) {
        return Some("[群名片]".to_owned());
    }
    if matches!(kind.as_deref(), Some("share_user")) {
        return Some("[个人名片]".to_owned());
    }
    if matches!(kind.as_deref(), Some("merge_forward")) {
        return Some("[合并转发消息]".to_owned());
    }

    // 3. Feishu `post` rich-text JSON (`{"zh_cn": {"title":..., "content":[[...]]}}` or direct).
    if let Some(post_text) = extract_feishu_post_json(val) {
        return Some(post_text);
    }

    // 4. Feishu interactive card JSON (v1 & v2).
    if matches!(kind.as_deref(), Some("interactive" | "card"))
        || val.get("header").is_some()
        || val.get("elements").is_some()
        || val.pointer("/body/elements").is_some()
        || val.get("i18n_elements").is_some()
    {
        if let Some(card_text) = extract_interactive_card_json(val) {
            return Some(card_text);
        }
        return Some("[卡片消息]".to_owned());
    }

    // 5. Fallback `title` / `template` fields.
    if let Some(title) = val
        .get("title")
        .or_else(|| val.get("template"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(title.to_owned());
    }

    // Never dump raw JSON objects into chat bubbles when a known msg_type was given.
    media_fallback_label(msg_type)
}

fn extract_feishu_post_json(val: &Value) -> Option<String> {
    let post_obj = if val.get("content").and_then(Value::as_array).is_some() {
        val
    } else {
        val.get("zh_cn")
            .or_else(|| val.get("en_us"))
            .or_else(|| val.get("ja_jp"))
            .or_else(|| {
                val.as_object().and_then(|map| {
                    map.values()
                        .find(|v| v.get("content").and_then(Value::as_array).is_some())
                })
            })?
    };

    let paragraphs = post_obj.get("content")?.as_array()?;
    let mut lines: Vec<String> = Vec::new();
    if let Some(title) = post_obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(title.to_owned());
    }

    for para in paragraphs {
        let Some(nodes) = para.as_array() else {
            continue;
        };
        let mut line = String::new();
        for node in nodes {
            let tag = node.get("tag").and_then(Value::as_str).unwrap_or("");
            match tag {
                "text" | "md" | "code_block" => {
                    if let Some(t) = node.get("text").and_then(Value::as_str) {
                        line.push_str(t);
                    }
                }
                "a" => {
                    let t = node
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let href = node
                        .get("href")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(label) = t.or(href) {
                        line.push_str(label);
                    }
                }
                "at" => {
                    let name = node
                        .get("user_name")
                        .or_else(|| node.get("name"))
                        .or_else(|| node.get("user_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(n) = name {
                        push_mention(&mut line, n);
                    }
                }
                "img" => push_inline_label(&mut line, "[图片]"),
                "media" => push_inline_label(&mut line, "[视频]"),
                "emotion" => push_inline_label(&mut line, "[表情]"),
                "hr" => {
                    if !line.is_empty() {
                        lines.push(std::mem::take(&mut line));
                    }
                }
                _ => {
                    if let Some(t) = node.get("text").and_then(Value::as_str) {
                        line.push_str(t);
                    }
                }
            }
        }
        let cleaned = line.trim();
        if !cleaned.is_empty() {
            lines.push(cleaned.to_owned());
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn extract_interactive_card_json(val: &Value) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();

    // Header title (v1: header.title.content, v2: header.title.content / header.subtitle.content).
    if let Some(header) = val.get("header") {
        if let Some(title) = extract_text_field(header.get("title")) {
            parts.push(title);
        }
        if let Some(subtitle) = extract_text_field(header.get("subtitle")) {
            parts.push(subtitle);
        }
    } else if let Some(title) = val
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(title.to_owned());
    }

    // Elements array: v2 `body.elements`, v1 `elements`, or `i18n_elements`.
    let elements = val
        .pointer("/body/elements")
        .or_else(|| val.get("elements"))
        .or_else(|| val.pointer("/i18n_elements/zh_cn"))
        .or_else(|| val.pointer("/i18n_elements/en_us"))
        .or_else(|| {
            val.get("i18n_elements")
                .and_then(Value::as_object)
                .and_then(|m| m.values().next())
        })
        .and_then(Value::as_array);

    if let Some(elems) = elements {
        collect_card_elements(elems, &mut parts, 0);
    }

    // Deduplicate adjacent identical lines and join cleanly.
    let mut deduped: Vec<String> = Vec::with_capacity(parts.len());
    for part in parts {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if deduped.last().is_some_and(|prev| prev == p) {
            continue;
        }
        deduped.push(p.to_owned());
    }

    if deduped.is_empty() {
        None
    } else {
        Some(deduped.join("\n"))
    }
}

fn extract_text_field(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.as_str() {
        let t = s.trim();
        return (!t.is_empty()).then(|| t.to_owned());
    }
    for key in ["content", "text", "zh_cn", "en_us"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_owned());
            }
        }
    }
    if let Some(i18n) = v.get("i18n") {
        return extract_text_field(Some(i18n));
    }
    None
}

fn collect_card_elements(elems: &[Value], out: &mut Vec<String>, depth: usize) {
    if depth > 6 || out.len() >= 64 {
        return;
    }
    for elem in elems {
        if out.len() >= 64 {
            break;
        }
        let tag = elem.get("tag").and_then(Value::as_str).unwrap_or("");
        match tag {
            "markdown" | "lark_md" | "plain_text" => {
                if let Some(s) = extract_text_field(Some(elem)) {
                    out.push(s);
                }
            }
            "div" => {
                if let Some(s) = extract_text_field(elem.get("text")) {
                    out.push(s);
                }
                if let Some(fields) = elem.get("fields").and_then(Value::as_array) {
                    for f in fields {
                        if let Some(s) = extract_text_field(f.get("text")) {
                            out.push(s);
                        }
                    }
                }
            }
            "img" | "image" => {
                if let Some(alt) = extract_text_field(elem.get("alt")) {
                    out.push(format!("[图片: {alt}]"));
                } else {
                    out.push("[图片]".to_owned());
                }
            }
            "note" | "collapsible_panel" | "form" => {
                if let Some(title) = extract_text_field(elem.pointer("/header/title")) {
                    out.push(title);
                }
                if let Some(nested) = elem.get("elements").and_then(Value::as_array) {
                    collect_card_elements(nested, out, depth + 1);
                }
            }
            "column_set" => {
                if let Some(cols) = elem.get("columns").and_then(Value::as_array) {
                    for col in cols {
                        if let Some(nested) = col.get("elements").and_then(Value::as_array) {
                            collect_card_elements(nested, out, depth + 1);
                        }
                    }
                }
            }
            "action" | "button" | "hr" | "overflow" | "select_static" | "date_picker" => {
                // Skip interactive button chrome to keep summaries crisp.
            }
            _ => {
                if let Some(s) = extract_text_field(elem.get("text")) {
                    out.push(s);
                } else if let Some(s) = extract_text_field(Some(elem)) {
                    out.push(s);
                }
                if let Some(nested) = elem.get("elements").and_then(Value::as_array) {
                    collect_card_elements(nested, out, depth + 1);
                }
            }
        }
    }
}

/// Normalize Feishu / `lark-cli` XML/HTML markup and entities into clean plain text.
pub fn normalize_markup(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    // Context stack for `<a href="...">` and `<at ...>name</at>`.
    let mut anchor_href: Option<(String, usize)> = None;
    let mut at_start: Option<(Option<String>, usize)> = None;

    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some((tag, end_idx)) = parse_tag(&input[i..])
        {
            let name = tag.name.as_str();
            if tag.is_closing {
                match name {
                    "p" | "div" | "li" | "blockquote" | "pre" | "h1" | "h2" | "h3" | "h4"
                    | "h5" | "h6" | "tr" | "card" => {
                        ensure_newline(&mut out);
                    }
                    "a" => {
                        if let Some((href, start_len)) = anchor_href.take()
                            && out[start_len..].trim().is_empty()
                            && !href.is_empty()
                        {
                            out.push_str(&href);
                        }
                    }
                    "at" => {
                        if let Some((attr_name, start_len)) = at_start.take() {
                            let inner = out[start_len..].trim().to_owned();
                            out.truncate(start_len);
                            let label = if !inner.is_empty() {
                                Some(inner)
                            } else {
                                attr_name
                            };
                            if let Some(l) = label {
                                push_mention(&mut out, &l);
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                match name {
                    "br" | "hr" => {
                        out.push('\n');
                    }
                    "p" | "div" | "li" | "blockquote" | "pre" | "h1" | "h2" | "h3" | "h4"
                    | "h5" | "h6" | "tr" => {
                        if !out.is_empty() {
                            ensure_newline(&mut out);
                        }
                    }
                    "card" => {
                        let title = extract_attr(tag.attrs, &["title"])
                            .map(|t| decode_html_entities(&t))
                            .map(|t| t.trim().to_owned())
                            .filter(|t| !t.is_empty());
                        if tag.is_self_closing {
                            match title {
                                Some(t) => push_inline_label(&mut out, &format!("[卡片: {t}]")),
                                None => push_inline_label(&mut out, "[卡片消息]"),
                            }
                        } else {
                            if !out.is_empty() {
                                ensure_newline(&mut out);
                            }
                            if let Some(t) = title {
                                out.push_str(&t);
                                out.push('\n');
                            }
                            // Consume one immediate newline right after `<card ...>` so we
                            // don't produce an extra blank line between title and body.
                            if input.as_bytes().get(i + end_idx) == Some(&b'\r')
                                && input.as_bytes().get(i + end_idx + 1) == Some(&b'\n')
                            {
                                i += 2;
                            } else if input.as_bytes().get(i + end_idx) == Some(&b'\n') {
                                i += 1;
                            }
                        }
                    }
                    "file" => {
                        let fname = extract_attr(tag.attrs, &["name", "file_name", "title"])
                            .map(|v| decode_html_entities(&v))
                            .map(|v| v.trim().to_owned())
                            .filter(|v| !v.is_empty());
                        let label = match fname {
                            Some(n) => format!("[文件: {n}]"),
                            None => "[文件]".to_owned(),
                        };
                        push_inline_label(&mut out, &label);
                    }
                    "folder" => {
                        let fname = extract_attr(tag.attrs, &["name", "folder_name", "title"])
                            .map(|v| decode_html_entities(&v))
                            .map(|v| v.trim().to_owned())
                            .filter(|v| !v.is_empty());
                        let label = match fname {
                            Some(n) => format!("[文件夹: {n}]"),
                            None => "[文件夹]".to_owned(),
                        };
                        push_inline_label(&mut out, &label);
                    }
                    "location" => {
                        let lname = extract_attr(tag.attrs, &["name", "title"])
                            .map(|v| decode_html_entities(&v))
                            .map(|v| v.trim().to_owned())
                            .filter(|v| !v.is_empty());
                        let label = match lname {
                            Some(n) => format!("[位置: {n}]"),
                            None => "[位置]".to_owned(),
                        };
                        push_inline_label(&mut out, &label);
                    }
                    "share_chat" => push_inline_label(&mut out, "[群名片]"),
                    "share_user" => push_inline_label(&mut out, "[个人名片]"),
                    "merge_forward" => push_inline_label(&mut out, "[合并转发消息]"),
                    "img" | "image" => {
                        push_inline_label(&mut out, "[图片]");
                    }
                    "audio" => {
                        push_inline_label(&mut out, "[语音]");
                    }
                    "media" | "video" => {
                        push_inline_label(&mut out, "[视频]");
                    }
                    "sticker" | "emotion" => {
                        push_inline_label(&mut out, "[表情]");
                    }
                    "at" => {
                        let attr_name = extract_attr(tag.attrs, &["name", "user_name"])
                            .map(|v| decode_html_entities(&v))
                            .map(|v| v.trim().to_owned())
                            .filter(|v| !v.is_empty());
                        if tag.is_self_closing {
                            if let Some(n) = attr_name {
                                push_mention(&mut out, &n);
                            }
                        } else {
                            at_start = Some((attr_name, out.len()));
                        }
                    }
                    "a" => {
                        let href = extract_attr(tag.attrs, &["href"])
                            .map(|v| decode_html_entities(&v))
                            .map(|v| v.trim().to_owned())
                            .unwrap_or_default();
                        if tag.is_self_closing {
                            if !href.is_empty() {
                                out.push_str(&href);
                            }
                        } else {
                            anchor_href = Some((href, out.len()));
                        }
                    }
                    _ => {
                        // Unwrap formatting tags (`<b>`, `<span>`, `<code>`, etc.).
                    }
                }
            }
            i += end_idx;
            continue;
        }

        // Copy raw text up to the next `<`, decoding HTML entities along the way.
        let rest = &input[i..];
        let first_len = rest.chars().next().map_or(1, char::len_utf8);
        let next_lt = rest[first_len..]
            .find('<')
            .map(|p| p + first_len)
            .unwrap_or(rest.len());
        let chunk = &rest[..next_lt];
        out.push_str(&decode_html_entities(chunk));
        i += next_lt;
    }

    // Flush unclosed `<a href>` / `<at>` if input was truncated.
    if let Some((href, start_len)) = anchor_href
        && out[start_len..].trim().is_empty()
        && !href.is_empty()
    {
        out.push_str(&href);
    }
    if let Some((attr_name, start_len)) = at_start {
        let inner = out[start_len..].trim().to_owned();
        out.truncate(start_len);
        if let Some(l) = (!inner.is_empty()).then_some(inner).or(attr_name) {
            push_mention(&mut out, &l);
        }
    }

    let cleaned_brackets = replace_lark_cli_media_placeholders(&out);
    let cleaned_mentions = strip_lark_cli_open_id_mentions(&cleaned_brackets);
    collapse_whitespace(&cleaned_mentions)
}

#[derive(Debug)]
struct ParsedTag<'a> {
    name: String,
    attrs: &'a str,
    is_closing: bool,
    is_self_closing: bool,
}

fn is_known_feishu_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "br"
            | "hr"
            | "a"
            | "at"
            | "file"
            | "folder"
            | "location"
            | "share_chat"
            | "share_user"
            | "merge_forward"
            | "img"
            | "image"
            | "audio"
            | "media"
            | "video"
            | "sticker"
            | "emotion"
            | "card"
            | "b"
            | "strong"
            | "i"
            | "em"
            | "u"
            | "s"
            | "del"
            | "span"
            | "code"
            | "pre"
            | "blockquote"
            | "ul"
            | "ol"
            | "li"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "table"
            | "thead"
            | "tbody"
            | "tr"
            | "td"
            | "th"
            | "text"
            | "markdown"
            | "lark_md"
            | "figure"
            | "font"
            | "sub"
            | "sup"
    )
}

/// Parse a tag starting at index 0 of `s` (which begins with `<`).
/// Returns `(ParsedTag, consumed_bytes)` only for recognized Feishu/HTML tags so
/// ordinary `<` comparisons like `a < b && c > d` are preserved verbatim.
fn parse_tag(s: &str) -> Option<(ParsedTag<'_>, usize)> {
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
        && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_' || bytes[idx] == b'-')
    {
        idx += 1;
    }
    let name = s[name_start..idx].to_ascii_lowercase();
    if !is_known_feishu_tag(&name) {
        return None;
    }

    // Must be followed by whitespace, `/`, or `>`.
    if idx >= bytes.len() {
        return None;
    }
    let delim = bytes[idx];
    if !delim.is_ascii_whitespace() && delim != b'>' && delim != b'/' {
        return None;
    }

    // Scan to closing `>` while respecting single/double quoted attribute values.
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
            let raw_attrs = &s[attrs_start..idx];
            let trimmed_attrs = raw_attrs.trim();
            let (is_self_closing, attrs) = if let Some(stripped) = trimmed_attrs.strip_suffix('/') {
                (true, stripped.trim())
            } else {
                (false, trimmed_attrs)
            };
            return Some((
                ParsedTag {
                    name,
                    attrs,
                    is_closing,
                    is_self_closing,
                },
                idx + 1,
            ));
        } else if b == b'<' {
            // Unclosed `<` before another `<` — treat as plain text.
            return None;
        }
        idx += 1;
    }
    None
}

fn extract_attr(attrs: &str, keys: &[&str]) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = &attrs[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let v = &attrs[val_start..i];
            if i < bytes.len() && bytes[i] == q {
                i += 1;
            }
            v
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &attrs[val_start..i]
        };

        if keys.iter().any(|k| key.eq_ignore_ascii_case(k)) {
            return Some(val.to_owned());
        }
    }
    None
}

/// Decode standard named and numeric HTML entities (`&amp;`, `&lt;`, `&gt;`,
/// `&quot;`, `&#39;`, `&apos;`, `&nbsp;`, `&#NNN;`, `&#xHHH;`).
pub fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some((decoded, consumed)) = try_decode_entity(&input[i..])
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

fn try_decode_entity(s: &str) -> Option<(String, usize)> {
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

/// Replace `lark-cli` media key placeholders such as `[Image: img_v3_...]` with
/// crisp Chinese media labels (`[图片]`, `[文件]`, `[语音]`, `[视频]`, `[表情]`).
fn replace_lark_cli_media_placeholders(input: &str) -> String {
    const PREFIXES: &[(&str, &str)] = &[
        ("[Image: ", "[图片]"),
        ("[File: ", "[文件]"),
        ("[Audio: ", "[语音]"),
        ("[Video: ", "[视频]"),
        ("[Media: ", "[视频]"),
        ("[Sticker: ", "[表情]"),
    ];

    if !PREFIXES.iter().any(|(p, _)| input.contains(p)) {
        return input.to_owned();
    }

    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let next_match = PREFIXES
            .iter()
            .filter_map(|(prefix, label)| rest.find(prefix).map(|pos| (pos, *prefix, *label)))
            .min_by_key(|(pos, _, _)| *pos);

        let Some((pos, prefix, label)) = next_match else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let after_prefix = &rest[pos + prefix.len()..];
        if let Some(close) = after_prefix.find(']') {
            let key = after_prefix[..close].trim();
            // Only replace opaque Feishu keys (`img_...`, `file_...`, etc.), never arbitrary text.
            if !key.is_empty()
                && !key.chars().any(char::is_whitespace)
                && key.len() <= 128
                && (key.starts_with("img_")
                    || key.starts_with("file_")
                    || key.starts_with("om_")
                    || key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
            {
                out.push_str(label);
                rest = &after_prefix[close + 1..];
                continue;
            }
        }
        out.push_str(prefix);
        rest = after_prefix;
    }
    out
}

/// Strip noisy Feishu open_id suffixes in `lark-cli` mentions like `@张三(ou_abc123...)` -> `@张三`.
fn strip_lark_cli_open_id_mentions(input: &str) -> String {
    if !input.contains("(ou_") && !input.contains("(on_") && !input.contains("(cli_") {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('(') {
        let after = &rest[open + 1..];
        if (after.starts_with("ou_") || after.starts_with("on_") || after.starts_with("cli_"))
            && let Some(close) = after.find(')')
        {
            let token = &after[..close];
            if token.len() >= 8
                && token.len() <= 80
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                out.push_str(&rest[..open]);
                rest = &after[close + 1..];
                continue;
            }
        }
        out.push_str(&rest[..open + 1]);
        rest = after;
    }
    out.push_str(rest);
    out
}

fn ensure_newline(out: &mut String) {
    if !out.ends_with('\n') {
        out.push('\n');
    }
}

fn push_inline_label(out: &mut String, label: &str) {
    if let Some(last) = out.chars().last()
        && !last.is_whitespace()
    {
        out.push(' ');
    }
    out.push_str(label);
}

fn push_mention(out: &mut String, name: &str) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    if trimmed.starts_with('@') {
        out.push_str(trimmed);
    } else {
        out.push('@');
        out.push_str(trimmed);
    }
}

fn collapse_whitespace(input: &str) -> String {
    let normalized = input
        .replace("\r\n", "\n")
        .replace(['\r', '\u{2028}', '\u{2029}'], "\n")
        .replace('\u{00a0}', " ");

    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;
    for raw_line in normalized.split('\n') {
        let trimmed_end = raw_line.trim_end();
        if trimmed_end.trim().is_empty() {
            if !lines.is_empty() && blank_run == 0 {
                lines.push(String::new());
                blank_run += 1;
            }
        } else {
            blank_run = 0;
            lines.push(trimmed_end.to_owned());
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n").trim().to_owned()
}

/// Resolve a clean, human-readable Feishu sender label for message display,
/// never emitting raw `sha256:...` hashes or opaque `cli_*` / `ou_*` IDs.
pub fn resolve_feishu_sender_label(
    sender_obj: Option<&Value>,
    known_names: &HashMap<String, String>,
    self_open_id: Option<&str>,
) -> String {
    let Some(sender) = sender_obj else {
        return "飞书成员".to_owned();
    };

    let sender_id = sender
        .get("id")
        .or_else(|| sender.get("open_id"))
        .or_else(|| sender.get("user_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let (Some(sid), Some(me)) = (sender_id, self_open_id)
        && sid == me
    {
        return "self".to_owned();
    }

    if let Some(explicit) = sender
        .get("name")
        .or_else(|| sender.get("display_name"))
        .or_else(|| sender.get("sender_name"))
        .and_then(Value::as_str)
        .map(sanitize_sender_label)
        .filter(|s| !s.is_empty() && !is_opaque_sender_token(s))
    {
        return explicit;
    }

    if let Some(sid) = sender_id
        && let Some(resolved) = known_names
            .get(sid)
            .map(|s| sanitize_sender_label(s))
            .filter(|s| !s.is_empty() && !is_opaque_sender_token(s))
    {
        return resolved;
    }

    let sender_type = sender
        .get("sender_type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let id_type = sender
        .get("id_type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let is_agent = sender
        .get("is_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if matches!(sender_type.as_deref(), Some("app" | "bot"))
        || matches!(id_type.as_deref(), Some("app_id"))
        || is_agent
        || sender_id.is_some_and(|s| s.starts_with("cli_"))
    {
        return "飞书机器人".to_owned();
    }

    if matches!(sender_type.as_deref(), Some("system")) {
        return "系统通知".to_owned();
    }

    if let Some(sid) = sender_id
        && matches!(sid, "self" | "me" | "human")
    {
        return "self".to_owned();
    }

    "飞书成员".to_owned()
}

fn sanitize_sender_label(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_opaque_sender_token(raw: &str) -> bool {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    lower.starts_with("sha256:")
        || lower.starts_with("cli_")
        || lower.starts_with("ou_")
        || lower.starts_with("on_")
        || (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_paragraphs_divs_breaks_and_links() {
        assert_eq!(
            normalize_feishu_content(
                "<p>https://uzso7xhf02.feishu.cn/docx/FzvOdhOh?from=auth_notice&hash=a76974</p>",
                None
            ),
            "https://uzso7xhf02.feishu.cn/docx/FzvOdhOh?from=auth_notice&hash=a76974"
        );
        assert_eq!(
            normalize_feishu_content("<p>第一段</p><p>第二段</p>", None),
            "第一段\n第二段"
        );
        assert_eq!(
            normalize_feishu_content("<div>Hello<br/>World<br />2026</div>", None),
            "Hello\nWorld\n2026"
        );
        assert_eq!(
            normalize_feishu_content(
                "<p>请看 <a href=\"https://feishu.cn/docx/abc\">项目方案</a></p>",
                None
            ),
            "请看 项目方案"
        );
        assert_eq!(
            normalize_feishu_content("<a href=\"https://feishu.cn/docx/abc\"></a>", None),
            "https://feishu.cn/docx/abc"
        );
    }

    #[test]
    fn formats_rich_media_tags_into_clean_chinese_labels() {
        assert_eq!(
            normalize_feishu_content(
                "<file key=\"file_v3_0213b_abc\" name=\"河图大纲.docx\"/>",
                None
            ),
            "[文件: 河图大纲.docx]"
        );
        assert_eq!(
            normalize_feishu_content(
                "<folder key=\"file_v3_01n6_abc\" name=\"项目工作流\"/>",
                None
            ),
            "[文件夹: 项目工作流]"
        );
        assert_eq!(
            normalize_feishu_content("<folder key=\"file_v3_01n6_abc\"/>", None),
            "[文件夹]"
        );
        assert_eq!(
            normalize_feishu_content("<file key=\"file_v3_0213b_abc\"/>", None),
            "[文件]"
        );
        assert_eq!(
            normalize_feishu_content("<img image_key=\"img_v3_123\"/>", None),
            "[图片]"
        );
        assert_eq!(
            normalize_feishu_content("<image key=\"img_v3_456\"/>", None),
            "[图片]"
        );
        assert_eq!(
            normalize_feishu_content("<audio key=\"file_v3_aud\" duration=\"4000\"/>", None),
            "[语音]"
        );
        assert_eq!(
            normalize_feishu_content("<media key=\"file_v3_vid\"/>", None),
            "[视频]"
        );
        assert_eq!(
            normalize_feishu_content("<video key=\"file_v3_vid\"/>", None),
            "[视频]"
        );
        assert_eq!(
            normalize_feishu_content("<sticker key=\"file_v3_stk\"/>", None),
            "[表情]"
        );
        assert_eq!(
            normalize_feishu_content(
                "[Image: img_v3_0213b_4fa01d29-d611-4be6-881c-ee5436e2579g]",
                None
            ),
            "[图片]"
        );
    }

    #[test]
    fn normalizes_mentions_and_html_entities() {
        assert_eq!(
            normalize_feishu_content("<p><at id=\"ou_123\">陆黄浩</at> 请查收</p>", None),
            "@陆黄浩 请查收"
        );
        assert_eq!(
            normalize_feishu_content("<at id=\"ou_123\">@陆黄浩</at>", None),
            "@陆黄浩"
        );
        assert_eq!(
            normalize_feishu_content("<at id=\"ou_123\" name=\"张三\"/>", None),
            "@张三"
        );
        assert_eq!(
            normalize_feishu_content(
                "<p>R&amp;D &lt;v2&gt; &quot;OK&quot; &#39;go&#39;&nbsp;now</p>",
                None
            ),
            "R&D <v2> \"OK\" 'go' now"
        );
    }

    #[test]
    fn extracts_xml_cards_and_interactive_json_cards() {
        let xml_card = "<card title=\"权限变更\">\n@陈大我(ou_4f780522fdfb3e0593579969e78b07fe) 与你分享了文件夹。\n</card>";
        assert_eq!(
            normalize_feishu_content(xml_card, None),
            "权限变更\n@陈大我 与你分享了文件夹。"
        );

        let bare_card = "<card>\n**AMD MOAT 项目** 「教程」\n正文内容\n</card>";
        let bare_out = normalize_feishu_content(bare_card, Some("interactive"));
        assert!(!bare_out.contains("<card>"));
        assert!(!bare_out.contains("</card>"));
        assert_eq!(bare_out, "**AMD MOAT 项目** 「教程」\n正文内容");

        let v1_card = r#"{"config":{"wide_screen_mode":true},"header":{"title":{"tag":"plain_text","content":"发布通知"}},"elements":[{"tag":"div","text":{"tag":"lark_md","content":"v0.3.2 已上线"}},{"tag":"action","actions":[{"tag":"button","text":{"tag":"plain_text","content":"忽略"}}]},{"tag":"note","elements":[{"tag":"plain_text","content":"集群: prod"}]}]}"#;
        assert_eq!(
            normalize_feishu_content(v1_card, Some("interactive")),
            "发布通知\nv0.3.2 已上线\n集群: prod"
        );

        let v2_card = r#"{"schema":"2.0","header":{"title":{"tag":"plain_text","content":"审批提醒"}},"body":{"elements":[{"tag":"markdown","content":"请审批预算单"}]}}"#;
        assert_eq!(
            normalize_feishu_content(v2_card, None),
            "审批提醒\n请审批预算单"
        );

        let post_json = r#"{"zh_cn":{"title":"周报","content":[[{"tag":"text","text":"进度正常 "},{"tag":"a","text":"查看文档","href":"https://feishu.cn/docx/1"}],[{"tag":"at","user_name":"Alice"},{"tag":"img","image_key":"img_1"}]]}}"#;
        assert_eq!(
            normalize_feishu_content(post_json, Some("post")),
            "周报\n进度正常 查看文档\n@Alice [图片]"
        );

        let file_json = r#"{"file_key":"file_v3_1","file_name":"河图大纲.docx"}"#;
        assert_eq!(
            normalize_feishu_content(file_json, Some("file")),
            "[文件: 河图大纲.docx]"
        );
    }

    #[test]
    fn preserves_plain_text_and_non_tag_angle_brackets() {
        assert_eq!(
            normalize_feishu_content("配置好 保存 重启就可以了", None),
            "配置好 保存 重启就可以了"
        );
        assert_eq!(
            normalize_feishu_content("if a < b && c > d { return 1; }", None),
            "if a < b && c > d { return 1; }"
        );
        assert_eq!(normalize_feishu_content("[灵光一闪]", None), "[灵光一闪]");
    }

    #[test]
    fn resolves_clean_sender_labels_and_never_emits_raw_sha256_hashes() {
        let mut names = HashMap::new();
        names.insert("ou_human_1".to_owned(), "陆黄浩".to_owned());

        let app_sender = serde_json::json!({
            "id": "cli_c08abc1da138d00f",
            "id_type": "app_id",
            "sender_type": "app",
            "is_agent": false
        });
        let label = resolve_feishu_sender_label(Some(&app_sender), &names, Some("ou_me"));
        assert_eq!(label, "飞书机器人");
        assert!(!label.starts_with("sha256:"));

        let known_human = serde_json::json!({
            "id": "ou_human_1",
            "sender_type": "user"
        });
        assert_eq!(
            resolve_feishu_sender_label(Some(&known_human), &names, Some("ou_me")),
            "陆黄浩"
        );

        let self_sender = serde_json::json!({
            "id": "ou_me",
            "sender_type": "user"
        });
        assert_eq!(
            resolve_feishu_sender_label(Some(&self_sender), &names, Some("ou_me")),
            "self"
        );

        let unknown_human = serde_json::json!({
            "id": "ou_unknown_999",
            "sender_type": "user"
        });
        let unknown_label =
            resolve_feishu_sender_label(Some(&unknown_human), &names, Some("ou_me"));
        assert_eq!(unknown_label, "飞书成员");
        assert!(!unknown_label.starts_with("sha256:"));

        let spoofed_hash_name = serde_json::json!({
            "id": "cli_bot_1",
            "name": "sha256:a3388ef21485b94406c0be167cd515fe241ff374a5d1f32d8e8d939fcaf42f64",
            "sender_type": "app"
        });
        assert_eq!(
            resolve_feishu_sender_label(Some(&spoofed_hash_name), &names, None),
            "飞书机器人"
        );
    }
}
