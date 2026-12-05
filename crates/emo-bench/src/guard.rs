//! Guard comparison for SLO thresholds and baseline/candidate A/B reports.
//!
//! Guard configuration and report schemas are security boundaries: a typo in a
//! metric key must never turn a required check into a silent pass.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::report::{BenchReport, Metric, REPORT_SCHEMA_VERSION};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardDecision {
    Pass,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slo {
    /// Maximum acceptable p95 in microseconds.
    pub max_p95_micros: u128,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerfGuard {
    #[serde(default)]
    pub slo: BTreeMap<String, Slo>,
    /// Message-body canary hits allowed in benchmark artifacts and logs.
    /// The hard gate is 0; anything above it fails the run.
    #[serde(default)]
    pub canary_disk_scan_max_hits: usize,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardViolation {
    pub metric_index: usize,
    pub observed_p95_micros: u128,
    pub limit_micros: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardResult {
    pub decision: GuardDecision,
    pub violations: Vec<GuardViolation>,
    pub regressions: Vec<String>,
}

fn validate_canary_state(report: &BenchReport) -> Result<()> {
    if report.canary_disk_scan != "pass" || report.canary_hits != 0 {
        bail!("canary disk scan did not pass");
    }
    Ok(())
}

/// Compare a measured report with explicit SLOs.
///
/// Every configured SLO key must exist in the report and carry a finite p95.
/// Unknown keys, missing metrics, and missing values are configuration/report
/// errors and fail closed instead of being skipped. Metrics without an SLO are
/// recorded only, never blocked; live send/e2e observations are not implemented
/// in this slice and remain future owner-approved studies.
pub fn evaluate(report: &BenchReport, guard: &PerfGuard) -> Result<GuardResult> {
    validate_canary_state(report)?;
    if report.metrics.is_empty() {
        bail!("benchmark report metric map must not be empty");
    }

    let mut violations = Vec::new();
    for (index, (metric, slo)) in guard.slo.iter().enumerate() {
        let measured = report.metrics.get(metric).ok_or_else(|| {
            anyhow::anyhow!("SLO metric at index {index} is missing from the report")
        })?;
        let value = measured
            .p95_micros
            .ok_or_else(|| anyhow::anyhow!("SLO metric at index {index} has no p95 value"))?;
        if !value.is_finite() || value < 0.0 {
            bail!("SLO metric at index {index} has an invalid p95 value");
        }
        let observed = value.round() as u128;
        if observed > slo.max_p95_micros {
            violations.push(GuardViolation {
                metric_index: index,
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
    if baseline.schema_version != REPORT_SCHEMA_VERSION
        || candidate.schema_version != REPORT_SCHEMA_VERSION
    {
        bail!(
            "unsupported report schema version; expected schema {}",
            REPORT_SCHEMA_VERSION
        );
    }
    validate_canary_state(baseline)?;
    validate_canary_state(candidate)?;
    if baseline.scenario != candidate.scenario {
        bail!("baseline/candidate scenario mismatch");
    }
    if !tolerance.is_finite() || tolerance < 0.0 {
        bail!("baseline tolerance must be a finite non-negative number");
    }
    if baseline.metrics.is_empty() || candidate.metrics.is_empty() {
        bail!("baseline/candidate metric maps must not be empty");
    }

    let baseline_keys: BTreeSet<&String> = baseline.metrics.keys().collect();
    let candidate_keys: BTreeSet<&String> = candidate.metrics.keys().collect();
    if baseline_keys != candidate_keys {
        let missing: Vec<usize> = baseline_keys
            .difference(&candidate_keys)
            .enumerate()
            .map(|(index, _)| index)
            .collect();
        let extra: Vec<usize> = candidate_keys
            .difference(&baseline_keys)
            .enumerate()
            .map(|(index, _)| index)
            .collect();
        let mut details = Vec::new();
        if !missing.is_empty() {
            details.push(format!(
                "missing candidate metric indexes: {}",
                missing
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !extra.is_empty() {
            details.push(format!(
                "extra candidate metric indexes: {}",
                extra
                    .iter()
                    .map(usize::to_string)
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
    for (index, (name, base)) in baseline.metrics.iter().enumerate() {
        let base_p95 = base
            .p95_micros
            .ok_or_else(|| anyhow::anyhow!("baseline metric at index {index} has no p95 value"))?;
        let candidate_p95 = candidate
            .metrics
            .get(name)
            .and_then(|metric| metric.p95_micros)
            .ok_or_else(|| anyhow::anyhow!("candidate metric at index {index} has no p95 value"))?;
        if !base_p95.is_finite() || base_p95 < 0.0 {
            bail!("baseline metric at index {index} has an invalid p95 value");
        }
        if !candidate_p95.is_finite() || candidate_p95 < 0.0 {
            bail!("candidate metric at index {index} has an invalid p95 value");
        }
        let allowed = base_p95 * (1.0 + tolerance);
        if candidate_p95 > allowed {
            regressions.push(format!("metric at index {index}"));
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
            schema_version: crate::report::REPORT_SCHEMA_VERSION,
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
    fn guard_config_rejects_unknown_top_level_fields() {
        let error = serde_json::from_str::<PerfGuard>(r#"{"slos":{}}"#).unwrap_err();
        assert!(error.to_string().contains("unknown field `slos`"));
    }

    #[test]
    fn guard_config_rejects_unknown_slo_fields() {
        let error = serde_json::from_str::<PerfGuard>(
            r#"{"slo":{"desktop_status(hot)":{"max_p95_micros":5000,"max_p95_micro":5000}}}"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown field `max_p95_micro`"));
    }

    #[test]
    fn guard_rejects_unknown_slo_keys_without_echoing_them() {
        let secret_key = "private-message-body";
        let error = evaluate(&report(1_000), &guard_with(secret_key, 5_000)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("missing from the report"));
        assert!(!message.contains(secret_key));
    }

    #[test]
    fn guard_rejects_empty_metric_maps() {
        let mut empty = report(1_000);
        empty.metrics.clear();
        let error = evaluate(&empty, &PerfGuard::default()).unwrap_err();
        assert!(error.to_string().contains("must not be empty"));
    }

    #[test]
    fn guard_rejects_every_non_passing_canary_state() {
        for (state, hits) in [("fail", 0), ("pass", 1), ("not-scanned", 0)] {
            let mut report = report(1_000);
            report.canary_disk_scan = state.into();
            report.canary_hits = hits;
            let error = evaluate(&report, &PerfGuard::default()).unwrap_err();
            assert!(error.to_string().contains("canary disk scan did not pass"));
        }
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
    fn comparison_rejects_missing_candidate_metrics_without_echoing_keys() {
        let baseline = report(1_000);
        let mut candidate = report(900);
        let secret_key = "private-message-body";
        candidate.metrics.clear();
        candidate.metrics.insert(
            secret_key.into(),
            Metric {
                p50_micros: Some(1.0),
                p95_micros: Some(1.0),
                p99_micros: Some(1.0),
                max_micros: Some(1.0),
                samples: 1,
                body_bytes: 0,
            },
        );
        let error = compare(&baseline, &candidate, 0.1).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("metric key mismatch"));
        assert!(message.contains("missing candidate metric indexes"));
        assert!(!message.contains(secret_key));
    }

    #[test]
    fn comparison_rejects_extra_candidate_metrics_without_echoing_keys() {
        let baseline = report(1_000);
        let mut candidate = report(900);
        let secret_key = "private-message-body";
        candidate.metrics.insert(
            secret_key.into(),
            candidate.metrics["desktop_status(hot)"].clone(),
        );
        let error = compare(&baseline, &candidate, 0.1).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("extra candidate metric indexes"));
        assert!(!message.contains(secret_key));
    }

    #[test]
    fn comparison_rejects_empty_metric_maps() {
        let mut empty = report(1_000);
        empty.metrics.clear();
        assert!(compare(&empty, &empty, 0.1).is_err());
    }

    #[test]
    fn comparison_rejects_non_passing_canary_states() {
        let baseline = report(1_000);
        let mut candidate = report(900);
        candidate.canary_disk_scan = "not-scanned".into();
        assert!(compare(&baseline, &candidate, 0.1).is_err());
        candidate.canary_disk_scan = "pass".into();
        candidate.canary_hits = 1;
        assert!(compare(&baseline, &candidate, 0.1).is_err());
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
