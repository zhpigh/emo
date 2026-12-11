//! Strictly in-memory avatar data-URI validation and base64 encoding for `emo-mobile-core`.
//!
//! Hard zero-disk-avatar invariant:
//! - Avatars and group-owner avatars NEVER touch disk, SQLite, localStorage, or
//!   `PersistedDeviceMetadata`.
//! - Only bounded `data:image/{png,jpeg,webp,svg+xml};base64,...` URIs (`<= 32 KiB`) are
//!   accepted across mobile bridge and RAM store boundaries; arbitrary HTTP(S) URLs,
//!   `file://` paths, oversized payloads, invalid base64, and active/script-bearing SVGs
//!   are rejected fail-closed.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// Maximum allowed UTF-8 byte length of an in-memory avatar data URI (32 KiB).
pub const MAX_AVATAR_DATA_URI_BYTES: usize = 32_768;

/// Maximum allowed character length for an optional group/channel owner display name.
pub const MAX_OWNER_NAME_CHARS: usize = 128;

const ALLOWED_DATA_URI_PREFIXES: &[(&str, &str)] = &[
    ("data:image/png;base64,", "image/png"),
    ("data:image/jpeg;base64,", "image/jpeg"),
    ("data:image/webp;base64,", "image/webp"),
    ("data:image/svg+xml;base64,", "image/svg+xml"),
];

/// Validate and normalize an in-memory avatar `data:image/...;base64,...` URI.
///
/// Rejects arbitrary HTTP(S) URLs, `file://` paths, oversized payloads (> 32,768 bytes),
/// whitespace/control characters inside the payload, invalid base64, and unsafe SVGs.
pub fn sanitize_avatar_data_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_AVATAR_DATA_URI_BYTES {
        return None;
    }

    let (mime, payload) = ALLOWED_DATA_URI_PREFIXES
        .iter()
        .find_map(|(prefix, mime)| trimmed.strip_prefix(prefix).map(|rest| (*mime, rest)))?;

    if payload.is_empty() || !payload.len().is_multiple_of(4) {
        return None;
    }
    if !payload
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return None;
    }

    let decoded = STANDARD.decode(payload).ok()?;
    if decoded.is_empty() {
        return None;
    }

    if mime == "image/svg+xml" && !is_safe_svg_bytes(&decoded) {
        return None;
    }

    Some(trimmed.to_owned())
}

/// Encode raw image bytes into a validated `data:<mime>;base64,...` URI strictly in memory.
pub fn encode_avatar_data_uri(mime: &str, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let prefix = ALLOWED_DATA_URI_PREFIXES
        .iter()
        .find_map(|(p, m)| (*m == mime).then_some(*p))?;

    let encoded_len = bytes.len().div_ceil(3).saturating_mul(4);
    if prefix.len().saturating_add(encoded_len) > MAX_AVATAR_DATA_URI_BYTES {
        return None;
    }

    let mut uri = String::with_capacity(prefix.len() + encoded_len);
    uri.push_str(prefix);
    STANDARD.encode_string(bytes, &mut uri);
    sanitize_avatar_data_uri(&uri)
}

/// Sanitize an optional group/channel owner display name (strip control chars, trim, cap).
pub fn sanitize_owner_name(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|&c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_OWNER_NAME_CHARS).collect())
}

fn is_safe_svg_bytes(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let low = text.to_ascii_lowercase();
    if !low.contains("<svg") {
        return false;
    }
    // Permit only the static W3C SVG XML namespace URI; reject every other network/file URL.
    let scrubbed = low.replace("http://www.w3.org/2000/svg", "");
    for forbidden in [
        "<script",
        "javascript:",
        "vbscript:",
        "data:text/html",
        "<foreignobject",
        "<iframe",
        "<object",
        "<embed",
        "onload",
        "onerror",
        "onclick",
        "onmouseover",
        "onfocus",
        "onbegin",
        "http://",
        "https://",
        "file://",
    ] {
        if scrubbed.contains(forbidden) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_raster_and_safe_svg_data_uris() {
        let png = encode_avatar_data_uri(
            "image/png",
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3],
        )
        .expect("png encodes");
        assert!(png.starts_with("data:image/png;base64,"));
        assert_eq!(
            sanitize_avatar_data_uri(&png).as_deref(),
            Some(png.as_str())
        );

        let jpeg = encode_avatar_data_uri("image/jpeg", &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10])
            .expect("jpeg encodes");
        assert!(sanitize_avatar_data_uri(&jpeg).is_some());

        let webp = encode_avatar_data_uri("image/webp", b"RIFF\x00\x00\x00\x00WEBPVP8 ")
            .expect("webp encodes");
        assert!(sanitize_avatar_data_uri(&webp).is_some());

        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="30" fill="#008069"/></svg>"##;
        let svg_uri = encode_avatar_data_uri("image/svg+xml", svg).expect("safe svg encodes");
        assert!(sanitize_avatar_data_uri(&svg_uri).is_some());
    }

    #[test]
    fn rejects_urls_file_paths_oversized_and_script_svgs() {
        for bad in [
            "",
            "https://example.com/avatar.png",
            "http://127.0.0.1/avatar.png",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:image/gif;base64,R0lGODlhAQABAAAAACw=",
            "data:image/png;base64,not valid base64!",
            "data:image/png;base64,",
        ] {
            assert!(
                sanitize_avatar_data_uri(bad).is_none(),
                "expected `{bad}` to be rejected"
            );
        }

        let xss_svg =
            br#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><script>x</script></svg>"#;
        let raw_xss = format!("data:image/svg+xml;base64,{}", STANDARD.encode(xss_svg));
        assert!(sanitize_avatar_data_uri(&raw_xss).is_none());

        let oversized = vec![0xAAu8; MAX_AVATAR_DATA_URI_BYTES];
        assert!(encode_avatar_data_uri("image/png", &oversized).is_none());
        let raw_oversized = format!("data:image/png;base64,{}", STANDARD.encode(&oversized));
        assert!(raw_oversized.len() > MAX_AVATAR_DATA_URI_BYTES);
        assert!(sanitize_avatar_data_uri(&raw_oversized).is_none());
    }
}
