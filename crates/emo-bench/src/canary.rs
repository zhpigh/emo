//! Canary guardrails: benchmark artifacts and logs must not contain message bodies.
//!
//! The scan boundary includes the isolated daemon home, report JSON, captured
//! stdout/stderr text, in-memory server logs, and baseline/candidate reports.
//! Send request bodies stay in memory; their unique canary is part of every
//! artifact scan, so a copied send body is detected wherever it lands.

use std::io;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Dangerous JSON keys whose values are message bodies (or body wrappers).
pub const BODY_KEYS: [&str; 4] = ["body", "text", "content", "payload"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanaryFinding {
    pub path: PathBuf,
    pub kind: String,
}

/// Reversible encodings used on the benchmark's real IPC path. Daemon requests
/// carry message bodies as standard base64 in `body_base64`; accept the padded
/// and unpadded forms so a logger cannot bypass the gate by dropping padding.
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

/// Redact every recognized canary encoding from text that may be shown to a
/// user. Callers still avoid including untrusted values in errors in the first
/// place; this is the final boundary for paths and diagnostics.
pub fn redact_sensitive(text: &str, canary: &str) -> String {
    let mut redacted = text.to_owned();
    for encoding in canary_encodings(canary) {
        redacted = redacted.replace(&encoding, "<redacted-canary>");
    }
    redacted
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn safe_path(path: &Path, canaries: &[String]) -> PathBuf {
    let mut rendered = path.to_string_lossy().into_owned();
    for canary in canaries {
        rendered = redact_sensitive(&rendered, canary);
    }
    PathBuf::from(rendered)
}

/// Scan one or more output files for known canary strings and forbidden
/// body-shaped keys. Returns findings rather than printing content, so a hit
/// never leaks a body into the terminal.
pub fn scan(paths: &[PathBuf], canary: &str) -> io::Result<Vec<CanaryFinding>> {
    scan_with_canaries(paths, &[canary.to_owned()])
}

/// Scan files for several independent canaries.
pub fn scan_with_canaries(
    paths: &[PathBuf],
    canaries: &[String],
) -> io::Result<Vec<CanaryFinding>> {
    let mut findings = Vec::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        if let Some(name) = path.file_name() {
            let mut name_findings = scan_bytes(path, name.as_encoded_bytes(), canaries, false);
            for finding in &mut name_findings {
                finding.kind = "canary-filename".into();
            }
            findings.extend(name_findings);
        }
        let bytes = std::fs::read(path)?;
        findings.extend(scan_bytes(path, &bytes, canaries, true));
    }
    Ok(findings)
}

/// Scan an in-memory artifact without writing it to disk.
pub fn scan_bytes(
    path: &Path,
    bytes: &[u8],
    canaries: &[String],
    check_body_keys: bool,
) -> Vec<CanaryFinding> {
    let mut findings = Vec::new();
    for canary in canaries {
        if canary_encodings(canary)
            .iter()
            .any(|encoding| contains_bytes(bytes, encoding.as_bytes()))
        {
            findings.push(CanaryFinding {
                path: safe_path(path, canaries),
                kind: "canary-body".into(),
            });
        }
    }
    if check_body_keys && contains_body_key(bytes) {
        findings.push(CanaryFinding {
            path: safe_path(path, canaries),
            kind: "body-shaped-key".into(),
        });
    }
    findings
}

fn contains_body_key(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    if let Ok(value) = serde_json::from_str::<Value>(&text)
        && json_has_body_key(&value)
    {
        return true;
    }
    // Logs are not necessarily JSON. Keep a conservative quoted-key check for
    // those artifacts; the exact canary remains the primary body detector.
    BODY_KEYS
        .iter()
        .any(|key| text.contains(&format!("\"{key}\"")))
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

/// Verify a report can be serialized without any forbidden field.
pub fn report_is_clean(report: &impl Serialize, canary: &str) -> io::Result<bool> {
    let bytes = serde_json::to_vec(report).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(scan_bytes(
        Path::new("<serialized-report>"),
        &bytes,
        &[canary.to_owned()],
        true,
    )
    .is_empty())
}

fn missing_root_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "benchmark artifact root is missing or is not a directory",
    )
}

fn scan_root_error(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), "could not scan benchmark artifact root")
}

/// Validate that every regular file under a benchmark artifact root is clean.
/// The walk is recursive, checks file names as well as contents, and
/// deliberately does not follow symlinks. A missing or unreadable root fails
/// closed instead of being treated as an empty clean directory.
pub fn scan_directory_recursive(root: &Path, canary: &str) -> io::Result<Vec<CanaryFinding>> {
    scan_directory_with_canaries(root, &[canary.to_owned()])
}

pub fn scan_directory_with_canaries(
    root: &Path,
    canaries: &[String],
) -> io::Result<Vec<CanaryFinding>> {
    fn visit(
        root: &Path,
        directory: &Path,
        canaries: &[String],
        findings: &mut Vec<CanaryFinding>,
    ) -> io::Result<()> {
        let entries = std::fs::read_dir(directory).map_err(scan_root_error)?;
        for entry in entries {
            let entry = entry.map_err(scan_root_error)?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(scan_root_error)?;
            let relative = path.strip_prefix(root).unwrap_or(&path);
            if file_type.is_dir() {
                visit(root, &path, canaries, findings)?;
                continue;
            }
            if !file_type.is_file() {
                // Symlinks and special files are intentionally not followed.
                continue;
            }

            if let Some(name) = path.file_name() {
                let mut name_findings =
                    scan_bytes(relative, name.as_encoded_bytes(), canaries, false);
                for finding in &mut name_findings {
                    finding.kind = "canary-filename".into();
                }
                findings.extend(name_findings);
            }

            let bytes = std::fs::read(&path).map_err(|error| {
                io::Error::new(error.kind(), "could not read benchmark artifact")
            })?;
            findings.extend(scan_bytes(relative, &bytes, canaries, true));
        }
        Ok(())
    }

    let metadata = std::fs::symlink_metadata(root).map_err(|_| missing_root_error())?;
    if !metadata.is_dir() {
        return Err(missing_root_error());
    }
    let mut findings = Vec::new();
    visit(root, root, canaries, &mut findings)?;
    Ok(findings)
}

/// Backwards-compatible single-directory scanner used by callers that know
/// their artifacts are flat.
pub fn scan_directory(root: &Path, canary: &str) -> io::Result<Vec<CanaryFinding>> {
    let metadata = std::fs::symlink_metadata(root).map_err(|_| missing_root_error())?;
    if !metadata.is_dir() {
        return Err(missing_root_error());
    }
    let canaries = [canary.to_owned()];
    let mut findings = Vec::new();
    let entries = std::fs::read_dir(root).map_err(scan_root_error)?;
    for entry in entries {
        let entry = entry.map_err(scan_root_error)?;
        let file_type = entry.file_type().map_err(scan_root_error)?;
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if let Some(name) = path.file_name() {
            let mut name_findings = scan_bytes(&path, name.as_encoded_bytes(), &canaries, false);
            for finding in &mut name_findings {
                finding.kind = "canary-filename".into();
            }
            findings.extend(name_findings);
        }
        let bytes = std::fs::read(&path)
            .map_err(|error| io::Error::new(error.kind(), "could not read benchmark artifact"))?;
        findings.extend(scan_bytes(&path, &bytes, &canaries, true));
    }
    Ok(findings)
}

/// Collect human-readable output in memory, validate it, and only then emit it.
/// This prevents a canary from reaching redirected stdout/stderr files.
#[derive(Debug, Default)]
pub struct TextOutput {
    stdout: String,
    stderr: String,
}

impl TextOutput {
    pub fn push_stdout(&mut self, text: &str) {
        self.stdout.push_str(text);
        self.stdout.push('\n');
    }

    pub fn push_stderr(&mut self, text: &str) {
        self.stderr.push_str(text);
        self.stderr.push('\n');
    }

    pub fn findings(&self, canary: &str) -> Vec<CanaryFinding> {
        let canaries = [canary.to_owned()];
        let mut findings = scan_bytes(
            Path::new("<stdout>"),
            self.stdout.as_bytes(),
            &canaries,
            true,
        );
        findings.extend(scan_bytes(
            Path::new("<stderr>"),
            self.stderr.as_bytes(),
            &canaries,
            true,
        ));
        findings
    }

    pub fn emit(self) {
        if !self.stdout.is_empty() {
            print!("{}", self.stdout);
        }
        if !self.stderr.is_empty() {
            eprint!("{}", self.stderr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_canary_without_echoing_it() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(temp.path(), "prefix-UNIQUE-CANARY-suffix").unwrap();
        let findings = scan(&[temp.path().to_path_buf()], "UNIQUE-CANARY").unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "canary-body");
    }

    #[test]
    fn detects_base64_canary_without_echoing_it() {
        let canary = "UNIQUE-CANARY";
        let encoded = BASE64.encode(canary.as_bytes());
        let findings = scan_bytes(
            Path::new("guard-note.json"),
            format!(r#"{{"note":"{encoded}"}}"#).as_bytes(),
            &[canary.to_owned()],
            true,
        );
        assert!(findings.iter().any(|finding| finding.kind == "canary-body"));
        assert!(!format!("{findings:?}").contains(&encoded));
    }

    #[test]
    fn clean_report_passes() {
        assert!(report_is_clean(&json!({ "p95_micros": 42 }), "UNIQUE-CANARY").unwrap());
    }

    #[test]
    fn recursive_scan_finds_nested_temp_artifacts() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("run/logs");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("daemon.log"), "body=UNIQUE-CANARY").unwrap();
        let findings = scan_directory_recursive(temp.path(), "UNIQUE-CANARY").unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].path, Path::new("run/logs/daemon.log"));
    }

    #[test]
    fn file_scan_checks_filenames_without_echoing_them() {
        let temp = tempfile::tempdir().unwrap();
        let canary = "UNIQUE-CANARY";
        let path = temp.path().join(format!("{canary}.json"));
        std::fs::write(&path, "{}").unwrap();
        let findings = scan(&[path], canary).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "canary-filename");
        assert!(!format!("{findings:?}").contains(canary));
    }

    #[test]
    fn recursive_scan_checks_filenames_and_redacts_them() {
        let temp = tempfile::tempdir().unwrap();
        let canary = "UNIQUE-CANARY";
        std::fs::write(temp.path().join(format!("{canary}.log")), "clean").unwrap();
        let findings = scan_directory_recursive(temp.path(), canary).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "canary-filename");
        assert!(!format!("{findings:?}").contains(canary));
    }

    #[test]
    fn recursive_scan_fails_when_root_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let error =
            scan_directory_recursive(&temp.path().join("missing"), "UNIQUE-CANARY").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("artifact root"));
    }

    #[cfg(unix)]
    #[test]
    fn recursive_scan_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("body.log"), "UNIQUE-CANARY").unwrap();
        symlink(outside.path(), temp.path().join("linked")).unwrap();
        let findings = scan_directory_recursive(temp.path(), "UNIQUE-CANARY").unwrap();
        assert!(findings.is_empty());

        let root_link = temp.path().join("root-link");
        symlink(outside.path(), &root_link).unwrap();
        assert!(scan_directory_recursive(&root_link, "UNIQUE-CANARY").is_err());
    }

    #[test]
    fn send_body_canary_is_detected_in_any_artifact() {
        let findings = scan_bytes(
            Path::new("send-request-copy.json"),
            br#"{"text":"emo-bench-canary-in-memory-only"}"#,
            &["emo-bench-canary-in-memory-only".into()],
            true,
        );
        assert!(findings.iter().any(|finding| finding.kind == "canary-body"));
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == "body-shaped-key")
        );
    }

    #[test]
    fn captured_output_is_checked_before_emission() {
        let mut output = TextOutput::default();
        output.push_stdout("clean line");
        assert!(output.findings("UNIQUE-CANARY").is_empty());
        output.push_stderr("UNIQUE-CANARY");
        let findings = output.findings("UNIQUE-CANARY");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].path, Path::new("<stderr>"));
    }
}
