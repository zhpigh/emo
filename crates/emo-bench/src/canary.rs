//! Canary guardrails: benchmark artifacts and logs must not contain message bodies.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The fixture canary is a metadata-only marker: it is never printed to a log
/// or embedded in a JSON report. The scanner checks for the exact marker and a
/// fixed set of dangerous body-shaped JSON keys.
pub const BODY_KEYS: [&str; 4] = ["body", "text", "content", "payload"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanaryFinding {
    pub path: PathBuf,
    pub kind: String,
}

/// Scan one or more output files for a known canary string and forbidden
/// body-shaped keys. Returns findings rather than printing content, so a hit
/// never leaks a body into the terminal.
pub fn scan(paths: &[PathBuf], canary: &str) -> io::Result<Vec<CanaryFinding>> {
    let mut findings = Vec::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        let bytes = std::fs::read(path)?;
        if !canary.is_empty()
            && bytes
                .windows(canary.len())
                .any(|window| window == canary.as_bytes())
        {
            findings.push(CanaryFinding {
                path: path.clone(),
                kind: "canary-body".into(),
            });
        }
        let text = String::from_utf8_lossy(&bytes);
        if BODY_KEYS
            .iter()
            .any(|key| text.contains(&format!("\"{key}\"")))
        {
            findings.push(CanaryFinding {
                path: path.clone(),
                kind: "body-shaped-key".into(),
            });
        }
    }
    Ok(findings)
}

/// Verify a report can be serialized without any forbidden field.
pub fn report_is_clean(report: &impl Serialize, canary: &str) -> io::Result<bool> {
    let temp = tempfile::NamedTempFile::new()?;
    let path = temp.path().to_path_buf();
    serde_json::to_writer_pretty(std::fs::File::create(&path)?, report)
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(scan(&[path], canary)?.is_empty())
}

/// Validate that a directory containing benchmark artifacts has no canary hit.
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
}
