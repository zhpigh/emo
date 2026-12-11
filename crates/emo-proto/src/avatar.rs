//! Strictly in-memory avatar data-URI validation and zero-dependency base64 encoding.
//!
//! Avatars are NEVER persisted to SQLite or disk. Only bounded `data:image/...;base64,...`
//! URIs (<= 32 KiB) are accepted across plugin, daemon, and UI boundaries — arbitrary HTTP(S)
//! URLs, `file://` paths, and script-bearing SVGs are rejected fail-closed.

/// Maximum allowed UTF-8 byte length of an in-memory avatar data URI (32 KiB).
pub const MAX_AVATAR_DATA_URI_BYTES: usize = 32_768;

const ALLOWED_DATA_URI_PREFIXES: &[(&str, &str)] = &[
    ("data:image/png;base64,", "image/png"),
    ("data:image/jpeg;base64,", "image/jpeg"),
    ("data:image/webp;base64,", "image/webp"),
    ("data:image/svg+xml;base64,", "image/svg+xml"),
];

const B64_ENCODE_TABLE: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Validate and normalize an in-memory avatar `data:image/...;base64,...` URI.
///
/// Accepts ONLY:
/// - `data:image/png;base64,<valid-base64>`
/// - `data:image/jpeg;base64,<valid-base64>`
/// - `data:image/webp;base64,<valid-base64>`
/// - `data:image/svg+xml;base64,<valid-base64>` (with active script / event-handler rejection)
///
/// Rejects arbitrary HTTP(S) URLs, `file://` paths, oversized payloads (> 32,768 bytes),
/// whitespace/control characters, invalid base64, and unsafe SVG content.
pub fn sanitize_avatar_data_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_AVATAR_DATA_URI_BYTES {
        return None;
    }

    let (mime, payload) = ALLOWED_DATA_URI_PREFIXES
        .iter()
        .find_map(|(prefix, mime)| trimmed.strip_prefix(prefix).map(|rest| (*mime, rest)))?;

    if payload.is_empty() {
        return None;
    }

    let decoded = decode_base64_strict(payload)?;
    if decoded.is_empty() {
        return None;
    }

    if mime == "image/svg+xml" && !is_safe_svg_bytes(&decoded) {
        return None;
    }

    Some(trimmed.to_owned())
}

/// Encode raw image bytes into a validated `data:<mime>;base64,...` URI strictly in memory.
/// Returns `None` if `mime` is unsupported, `bytes` is empty, the resulting data URI exceeds
/// `MAX_AVATAR_DATA_URI_BYTES`, or an SVG contains disallowed active content.
pub fn encode_avatar_data_uri(mime: &str, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let prefix = ALLOWED_DATA_URI_PREFIXES
        .iter()
        .find_map(|(p, m)| (*m == mime).then_some(*p))?;

    // Fast pre-check before allocating base64 output.
    let encoded_len = bytes.len().div_ceil(3).saturating_mul(4);
    if prefix.len().saturating_add(encoded_len) > MAX_AVATAR_DATA_URI_BYTES {
        return None;
    }

    let mut uri = String::with_capacity(prefix.len() + encoded_len);
    uri.push_str(prefix);
    encode_base64_into(bytes, &mut uri);
    sanitize_avatar_data_uri(&uri)
}

/// Detect a supported raster image MIME type (`image/png`, `image/jpeg`, `image/webp`)
/// from magic bytes first, falling back to an optional HTTP `Content-Type` header hint.
pub fn detect_raster_image_mime(
    bytes: &[u8],
    content_type_hint: Option<&str>,
) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if let Some(hint) = content_type_hint {
        let bare = hint
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        return match bare.as_str() {
            "image/png" => Some("image/png"),
            "image/jpeg" | "image/jpg" => Some("image/jpeg"),
            "image/webp" => Some("image/webp"),
            _ => None,
        };
    }
    None
}

fn encode_base64_into(input: &[u8], out: &mut String) {
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(B64_ENCODE_TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_ENCODE_TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(B64_ENCODE_TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(B64_ENCODE_TABLE[(n & 0x3F) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(B64_ENCODE_TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(B64_ENCODE_TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.push(B64_ENCODE_TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(B64_ENCODE_TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(B64_ENCODE_TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_base64_strict(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let last_chunk_start = bytes.len() - 4;
    let (chunks, _) = bytes.as_chunks::<4>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx * 4 == last_chunk_start;
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return None;
            }
            let c = b64_val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = b64_val(chunk[2])?;
            let d = b64_val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Some(out)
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
        assert!(svg_uri.starts_with("data:image/svg+xml;base64,"));
        assert_eq!(
            sanitize_avatar_data_uri(&svg_uri).as_deref(),
            Some(svg_uri.as_str())
        );
    }

    #[test]
    fn rejects_urls_file_paths_oversized_and_script_svgs() {
        for bad in [
            "",
            "https://example.com/avatar.png",
            "http://127.0.0.1/avatar.png",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html;base64,PHNjcmlwdD4=",
            "data:image/gif;base64,R0lGODlh",
            "data:image/png;base64,",
            "data:image/png;base64,not valid base64!!!",
            "data:image/png;base64,AA=",
        ] {
            assert!(
                sanitize_avatar_data_uri(bad).is_none(),
                "expected `{bad}` to be rejected"
            );
        }

        // Reject script-bearing SVG
        let evil_svg =
            br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#;
        assert!(encode_avatar_data_uri("image/svg+xml", evil_svg).is_none());

        let onload_svg =
            br#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><rect width="10" height="10"/></svg>"#;
        assert!(encode_avatar_data_uri("image/svg+xml", onload_svg).is_none());

        // Reject oversized (> 32_768 bytes)
        let huge = vec![0xABu8; 25_000];
        assert!(encode_avatar_data_uri("image/png", &huge).is_none());
        let oversized_uri = format!(
            "data:image/png;base64,{}",
            "A".repeat(MAX_AVATAR_DATA_URI_BYTES)
        );
        assert!(sanitize_avatar_data_uri(&oversized_uri).is_none());
    }

    #[test]
    fn detects_raster_image_mime_from_magic_and_hint() {
        assert_eq!(
            detect_raster_image_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A], None),
            Some("image/png")
        );
        assert_eq!(
            detect_raster_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0], None),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_raster_image_mime(b"RIFF1234WEBP", None),
            Some("image/webp")
        );
        assert_eq!(
            detect_raster_image_mime(b"unknown", Some("image/jpeg; charset=binary")),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_raster_image_mime(b"unknown", Some("text/html")),
            None
        );
    }
}
