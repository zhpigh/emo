//! Canary guardrails: benchmark artifacts and logs must not contain message bodies.
//!
//! The scan boundary includes the isolated daemon home, report JSON, captured
//! stdout/stderr text, in-memory server logs, and baseline/candidate reports.
//! Send request bodies stay in memory; their unique canary is part of every
//! artifact scan, so a copied send body is detected wherever it lands.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Dangerous JSON keys whose values are message bodies (or body wrappers).
pub const BODY_KEYS: [&str; 4] = ["body", "text", "content", "payload"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanaryFinding {
    pub path: PathBuf,
    pub kind: String,
}

/// Scan one or more output files for a known canary string and forbidden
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
        if !canary.is_empty()
            && bytes
                .windows(canary.len())
                .any(|window| window == canary.as_bytes())
        {
            findings.push(CanaryFinding {
                path: path.to_path_buf(),
                kind: "canary-body".into(),
            });
        }
    }
    if check_body_keys && contains_body_key(bytes) {
        findings.push(CanaryFinding {
            path: path.to_path_buf(),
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

/// Validate that every regular file under a benchmark artifact root is clean.
/// The walk is recursive and deliberately does not follow symlinks.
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
        if !directory.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                visit(root, &path, canaries, findings)?;
            } else if file_type.is_file() {
                let bytes = std::fs::read(&path)?;
                findings.extend(scan_bytes(
                    path.strip_prefix(root).unwrap_or(&path),
                    &bytes,
                    canaries,
                    true,
                ));
            }
        }
        Ok(())
    }

    let mut findings = Vec::new();
    visit(root, root, canaries, &mut findings)?;
    Ok(findings)
}

/// Backwards-compatible single-directory scanner used by callers that know
/// their artifacts are flat.
pub fn scan_directory(root: &Path, canary: &str) -> io::Result<Vec<CanaryFinding>> {
    let mut paths = Vec::new();
    if root.exists() {
        for entry in std::fs::read_dir(root)? {
            let path = entry?.path();
            if path.is_file() {
                paths.push(path);
            }
        }
    }
    scan(&paths, canary)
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
