//! Guard comparison for SLO thresholds and baseline/candidate A/B reports.
//!
//! Guard configuration and report schemas are security boundaries: a typo in a
//! metric key must never turn a required check into a silent pass.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::report::{BenchReport, Metric};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardDecision {
    Pass,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slo {
    /// Maximum acceptable p95 in microseconds.
    pub max_p95_micros: u128,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PerfGuard {
    #[serde(default)]
    pub slo: BTreeMap<String, Slo>,
    /// Message-body canary hits allowed in benchmark artifacts and logs.
    /// The hard gate is 0; anything above it fails the run.
    #[serde(default)]
    pub canary_disk_scan_max_hits: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardViolation {
    pub metric: String,
    pub observed_p95_micros: u128,
    pub limit_micros: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardResult {
    pub decision: GuardDecision,
    pub violations: Vec<GuardViolation>,
    pub regressions: Vec<String>,
}

/// Compare a measured report with explicit SLOs.
///
/// Every configured SLO key must exist in the report and carry a finite p95.
/// Unknown keys, missing metrics, and missing values are configuration/report
/// errors and fail closed instead of being skipped. Metrics without an SLO are
/// recorded only, never blocked: real sends and e2e canary round trips belong
/// to that category in the first slice.
pub fn evaluate(report: &BenchReport, guard: &PerfGuard) -> Result<GuardResult> {
    if report.canary_disk_scan != "pass" || report.canary_hits != 0 {
        bail!("canary disk scan did not pass");
    }

    let mut violations = Vec::new();
    for (metric, slo) in &guard.slo {
        let measured = report
            .metrics
            .get(metric)
            .ok_or_else(|| anyhow::anyhow!("SLO metric {metric} is missing from the report"))?;
        let value = measured
            .p95_micros
            .ok_or_else(|| anyhow::anyhow!("SLO metric {metric} has no p95 value"))?;
        if !value.is_finite() || value < 0.0 {
            bail!("SLO metric {metric} has an invalid p95 value");
        }
        let observed = value.round() as u128;
        if observed > slo.max_p95_micros {
            violations.push(GuardViolation {
                metric: metric.clone(),
                observed_p95_micros: observed,
                limit_micros: slo.max_p95_micros,
            });
        }
    }

    let decision = if violations.is_empty() {
        GuardDecision::Pass
    } else {
        GuardDecision::Fail
    };
    Ok(GuardResult {
        decision,
        violations,
        regressions: Vec::new(),
    })
}

/// Return metric names whose candidate p95 regresses beyond `tolerance` of the
/// baseline p95.
///
/// Baseline and candidate reports must describe the same scenario and carry the
/// same metric key set. Missing files and parse errors are handled by
/// [`crate::report::load_report`]; missing/null values and key mismatches are
/// rejected here so an A/B comparison can never print a misleading pass.
pub fn compare(
    baseline: &BenchReport,
    candidate: &BenchReport,
    tolerance: f64,
) -> Result<Vec<String>> {
    if baseline.schema_version != candidate.schema_version {
        bail!(
            "baseline/candidate schema version mismatch: {} != {}",
            baseline.schema_version,
            candidate.schema_version
        );
    }
    if baseline.scenario != candidate.scenario {
        bail!(
            "baseline/candidate scenario mismatch: {} != {}",
            baseline.scenario,
            candidate.scenario
        );
    }
    if !tolerance.is_finite() || tolerance < 0.0 {
        bail!("baseline tolerance must be a finite non-negative number");
    }

    let baseline_keys: BTreeSet<&String> = baseline.metrics.keys().collect();
    let candidate_keys: BTreeSet<&String> = candidate.metrics.keys().collect();
    if baseline_keys != candidate_keys {
        let missing: Vec<&String> = baseline_keys.difference(&candidate_keys).copied().collect();
        let extra: Vec<&String> = candidate_keys.difference(&baseline_keys).copied().collect();
        let mut details = Vec::new();
        if !missing.is_empty() {
            details.push(format!(
                "missing candidate metrics: {}",
                missing
                    .iter()
                    .map(|name| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !extra.is_empty() {
            details.push(format!(
                "extra candidate metrics: {}",
                extra
                    .iter()
                    .map(|name| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        bail!(
            "baseline/candidate metric key mismatch ({})",
            details.join("; ")
        );
    }

    let mut regressions = Vec::new();
    for (name, base) in &baseline.metrics {
        let base_p95 = base
            .p95_micros
            .ok_or_else(|| anyhow::anyhow!("baseline metric {name} has no p95 value"))?;
        let candidate_p95 = candidate
            .metrics
            .get(name)
            .and_then(|metric| metric.p95_micros)
            .ok_or_else(|| anyhow::anyhow!("candidate metric {name} has no p95 value"))?;
        if !base_p95.is_finite() || base_p95 < 0.0 {
            bail!("baseline metric {name} has an invalid p95 value");
        }
        if !candidate_p95.is_finite() || candidate_p95 < 0.0 {
            bail!("candidate metric {name} has an invalid p95 value");
        }
        let allowed = base_p95 * (1.0 + tolerance);
        if candidate_p95 > allowed {
            regressions.push(name.clone());
        }
    }
    regressions.sort();
    Ok(regressions)
}

pub fn metric_p95(metrics: &BTreeMap<String, Metric>, name: &str) -> Option<u128> {
    metrics
        .get(name)
        .and_then(|metric| metric.p95_micros)
        .map(|value| value.round() as u128)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{BenchReport, Metric};

    fn report(p95: u128) -> BenchReport {
        let mut metrics = BTreeMap::new();
        metrics.insert(
            "desktop_status(hot)".into(),
            Metric {
                p50_micros: Some(p95 as f64 / 2.0),
                p95_micros: Some(p95 as f64),
                p99_micros: Some(p95 as f64),
                max_micros: Some(p95 as f64),
                samples: 10,
                body_bytes: 0,
            },
        );
        BenchReport {
            schema_version: 1,
            commit: "test-commit".into(),
            date: "2026-12-05".into(),
            mode: "offline".into(),
            machine: "test".into(),
            samples: 10,
            scenario: "test".into(),
            metrics,
            canary_hits: 0,
            canary_disk_scan: "pass".into(),
            notes: Vec::new(),
        }
    }

    fn guard_with(key: &str, limit: u128) -> PerfGuard {
        let mut guard = PerfGuard {
            canary_disk_scan_max_hits: 0,
            ..PerfGuard::default()
        };
        guard.slo.insert(
            key.into(),
            Slo {
                max_p95_micros: limit,
                note: None,
            },
        );
        guard
    }

    #[test]
    fn guard_fails_on_slo_regression() {
        let guard = guard_with("desktop_status(hot)", 5_000);
        assert_eq!(
            evaluate(&report(4_000), &guard).unwrap().decision,
            GuardDecision::Pass
        );
        let result = evaluate(&report(6_000), &guard).unwrap();
        assert_eq!(result.decision, GuardDecision::Fail);
        assert_eq!(result.violations.len(), 1);
    }

    #[test]
    fn guard_rejects_unknown_slo_keys() {
        let error = evaluate(&report(1_000), &guard_with("typo(hot)", 5_000)).unwrap_err();
        assert!(error.to_string().contains("missing from the report"));
    }

    #[test]
    fn guard_rejects_missing_p95_values() {
        let mut report = report(1_000);
        report
            .metrics
            .get_mut("desktop_status(hot)")
            .unwrap()
            .p95_micros = None;
        let error = evaluate(&report, &guard_with("desktop_status(hot)", 5_000)).unwrap_err();
        assert!(error.to_string().contains("has no p95 value"));
    }

    #[test]
    fn comparison_reports_only_regressions() {
        let baseline = report(1_000);
        let improved = report(900);
        let regressed = report(1_200);
        assert!(compare(&baseline, &improved, 0.1).unwrap().is_empty());
        assert_eq!(compare(&baseline, &regressed, 0.1).unwrap().len(), 1);
    }

    #[test]
    fn comparison_rejects_missing_candidate_metrics() {
        let baseline = report(1_000);
        let mut candidate = report(900);
        candidate.metrics.clear();
        let error = compare(&baseline, &candidate, 0.1).unwrap_err();
        assert!(error.to_string().contains("metric key mismatch"));
        assert!(error.to_string().contains("missing candidate metrics"));
    }

    #[test]
    fn comparison_rejects_extra_candidate_metrics() {
        let baseline = report(1_000);
        let mut candidate = report(900);
        candidate.metrics.insert(
            "extra(hot)".into(),
            candidate.metrics["desktop_status(hot)"].clone(),
        );
        let error = compare(&baseline, &candidate, 0.1).unwrap_err();
        assert!(error.to_string().contains("extra candidate metrics"));
    }

    #[test]
    fn comparison_rejects_null_baseline_and_candidate_values() {
        let baseline = report(1_000);
        let mut null_baseline = report(1_000);
        null_baseline
            .metrics
            .get_mut("desktop_status(hot)")
            .unwrap()
            .p95_micros = None;
        assert!(compare(&null_baseline, &baseline, 0.1).is_err());

        let mut null_candidate = report(900);
        null_candidate
            .metrics
            .get_mut("desktop_status(hot)")
            .unwrap()
            .p95_micros = None;
        assert!(compare(&baseline, &null_candidate, 0.1).is_err());
    }
}
