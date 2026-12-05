//! Benchmark reports contain timings, references, and metadata only.

use std::collections::BTreeMap;

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// Schema 2 records full-path MCP timings. Schema 1 measured an inner path and
/// is rejected so old and new numbers can never be silently compared.
pub const REPORT_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metric {
    // Framework-first baselines may ship before measured values exist.
    #[serde(default)]
    pub p50_micros: Option<f64>,
    #[serde(default)]
    pub p95_micros: Option<f64>,
    #[serde(default)]
    pub p99_micros: Option<f64>,
    #[serde(default)]
    pub max_micros: Option<f64>,
    pub samples: usize,
    pub body_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub schema_version: u32,
    pub commit: String,
    pub date: String,
    pub mode: String,
    pub machine: String,
    pub samples: usize,
    pub scenario: String,
    /// Keys are `tool/path[/limit].p95`; values are percentile summaries in µs.
    pub metrics: BTreeMap<String, Metric>,
    pub canary_hits: usize,
    pub canary_disk_scan: String,
    pub notes: Vec<String>,
}

impl BenchReport {
    /// Render a Markdown table without echoing sampled values, only summaries.
    pub fn markdown(&self) -> String {
        let mut lines = vec![
            format!("# emo benchmark report ({})", self.mode),
            String::new(),
            format!("- commit: `{}`", self.commit),
            format!("- date: {}", self.date),
            format!("- machine: {}", self.machine),
            format!("- scenario: {}", self.scenario),
            format!("- samples per variant: {}", self.samples),
            format!("- canary disk scan: {}", self.canary_disk_scan),
            String::new(),
            "| metric | p50 (µs) | p95 (µs) | p99 (µs) | max (µs) | samples |".to_string(),
            "| --- | ---: | ---: | ---: | ---: | ---: |".to_string(),
        ];
        for (name, metric) in &self.metrics {
            lines.push(format!(
                "| {name} | {} | {} | {} | {} | {} |",
                metric
                    .p50_micros
                    .map_or_else(|| "-".into(), |v| format!("{v:.0}")),
                metric
                    .p95_micros
                    .map_or_else(|| "-".into(), |v| format!("{v:.0}")),
                metric
                    .p99_micros
                    .map_or_else(|| "-".into(), |v| format!("{v:.0}")),
                metric
                    .max_micros
                    .map_or_else(|| "-".into(), |v| format!("{v:.0}")),
                metric.samples
            ));
        }
        if !self.notes.is_empty() {
            lines.push(String::new());
            lines.extend(self.notes.iter().cloned());
        }
        lines.join("\n")
    }

    pub fn write_json(&self, path: &std::path::Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::File::create(path)?;
        serde_json::to_writer_pretty(file, self)?;
        Ok(())
    }
}

/// Load a benchmark report with a clear, fail-closed error for missing,
/// malformed, or old-schema JSON. Metric-key and value validation happens in
/// `guard::compare`.
pub fn load_report(path: &std::path::Path) -> anyhow::Result<BenchReport> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read report {}", path.display()))?;
    let report: BenchReport = serde_json::from_str(&text)
        .with_context(|| format!("invalid report {}", path.display()))?;
    if report.schema_version != REPORT_SCHEMA_VERSION {
        anyhow::bail!(
            "unsupported report schema version {}; expected schema {} and a regenerated full-path baseline",
            report.schema_version,
            REPORT_SCHEMA_VERSION
        );
    }
    Ok(report)
}

pub fn git_commit() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .unwrap_or_else(|| "unknown".into())
}

pub fn machine_label() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loader_rejects_schema_one_without_comparing_inner_path_timings() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            temp.path(),
            r#"{
                "schema_version": 1,
                "commit": "old",
                "date": "2026-12-05",
                "mode": "offline",
                "machine": "test",
                "samples": 1,
                "scenario": "status",
                "metrics": {
                    "desktop_status(hot)": {
                        "p50_micros": 1.0,
                        "p95_micros": 2.0,
                        "p99_micros": 3.0,
                        "max_micros": 4.0,
                        "samples": 1,
                        "body_bytes": 0
                    }
                },
                "canary_hits": 0,
                "canary_disk_scan": "pass",
                "notes": []
            }"#,
        )
        .unwrap();
        let error = load_report(temp.path()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported report schema version 1")
        );
        assert!(error.to_string().contains("regenerated full-path baseline"));
    }
}
