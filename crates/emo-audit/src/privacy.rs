//! Privacy gate for audit artifacts.
//!
//! The report is metadata-only by construction. This module is the last
//! boundary: it refuses to emit a serialized report that contains a known
//! canary or a body-shaped JSON key, and it never renders the matched value.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::Serialize;
use serde_json::Value;

pub const AUDIT_CANARY_TEXT: &str = "emo-audit-canary-in-memory-only";
const BODY_KEYS: [&str; 4] = ["body", "text", "content", "payload"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryFinding {
    /// Fixed category only; never a path or matched value.
    pub kind: String,
}

/// Canaries explicitly supplied by the owner are additional detectors; their
/// value is never printed. The built-in canary covers test fixtures.
pub fn canaries() -> Vec<String> {
    let mut values = vec![AUDIT_CANARY_TEXT.to_owned()];
    if let Ok(value) = std::env::var("EMO_AUDIT_CANARY")
        && !value.is_empty()
    {
        values.push(value);
    }
    values
}

pub fn canary_encodings(canary: &str) -> Vec<String> {
    if canary.is_empty() {
        return Vec::new();
    }
    let encoded = BASE64.encode(canary.as_bytes());
    let mut encodings = vec![canary.to_owned(), encoded.clone()];
    let unpadded = encoded.trim_end_matches('=');
    if unpadded != encoded {
        encodings.push(unpadded.to_owned());
    }
    encodings
}

/// Final redaction boundary for fixed diagnostics that may have touched an
/// untrusted value. Callers still avoid interpolating untrusted input.
pub fn redact_sensitive(message: &str, canaries: &[String]) -> String {
    let mut redacted = message.to_owned();
    for canary in canaries {
        for encoding in canary_encodings(canary) {
            redacted = redacted.replace(&encoding, "<redacted>");
        }
    }
    redacted
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn json_has_body_key(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object.keys().any(|key| BODY_KEYS.contains(&key.as_str()))
                || object.values().any(json_has_body_key)
        }
        Value::Array(values) => values.iter().any(json_has_body_key),
        _ => false,
    }
}

/// Scan serialized bytes without ever including the matched value in a finding.
pub fn scan_bytes(bytes: &[u8], canaries: &[String], check_keys: bool) -> Vec<CanaryFinding> {
    let mut findings = Vec::new();
    for canary in canaries {
        if canary_encodings(canary)
            .iter()
            .any(|encoding| contains_bytes(bytes, encoding.as_bytes()))
        {
            findings.push(CanaryFinding {
                kind: "canary-hit".into(),
            });
        }
    }
    if check_keys {
        let text = String::from_utf8_lossy(bytes);
        let parsed = serde_json::from_str::<Value>(&text);
        let body_key = parsed.as_ref().is_ok_and(json_has_body_key)
            || BODY_KEYS
                .iter()
                .any(|key| text.contains(&format!("\"{key}\"")));
        if body_key {
            findings.push(CanaryFinding {
                kind: "body-shaped-key".into(),
            });
        }
    }
    findings
}

/// Verify that a report can be serialized without a privacy finding.
pub fn report_is_clean(report: &impl Serialize, canaries: &[String]) -> anyhow::Result<bool> {
    let bytes = serde_json::to_vec(report)
        .map_err(|_| anyhow::anyhow!("could not serialize isolation report"))?;
    Ok(scan_bytes(&bytes, canaries, true).is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canary_encodings_include_unpadded_base64() {
        let encodings = canary_encodings("secret");
        assert!(encodings.contains(&"secret".to_owned()));
        assert!(encodings.iter().any(|value| !value.contains('=')));
    }

    #[test]
    fn scan_reports_canary_without_echoing_it() {
        let canary = "unique-audit-canary-value";
        let bytes = format!("{{\"note\":\"{canary}\"}}").into_bytes();
        let findings = scan_bytes(&bytes, &[canary.to_owned()], false);
        assert_eq!(
            findings,
            vec![CanaryFinding {
                kind: "canary-hit".into()
            }]
        );
    }

    #[test]
    fn scan_rejects_body_shaped_json_keys() {
        let bytes = br#"{"note":"metadata","text":"private"}"#;
        let findings = scan_bytes(bytes, &[], true);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == "body-shaped-key")
        );
    }

    #[test]
    fn redaction_removes_every_known_encoding() {
        let message = format!("path/{} and {}", BASE64.encode(b"private"), "private");
        let redacted = redact_sensitive(&message, &["private".to_owned()]);
        assert!(!redacted.contains("private"));
        assert!(redacted.contains("<redacted>"));
    }
}
