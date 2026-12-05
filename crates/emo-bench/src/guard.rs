//! Guard comparison for SLO thresholds and baseline/candidate A/B reports.

use std::collections::BTreeMap;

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

/// Compare a measured report with explicit SLOs. Metrics without an SLO are
/// recorded only, never blocked: real sends and e2e canary round trips belong
/// to that category in the first slice.
pub fn evaluate(report: &BenchReport, guard: &PerfGuard) -> GuardResult {
    let mut violations = Vec::new();
    for (metric, slo) in &guard.slo {
        if let Some(value) = report.metrics.get(metric).and_then(|m| m.p95_micros) {
            let observed = value.round() as u128;
            if observed > slo.max_p95_micros {
                violations.push(GuardViolation {
                    metric: metric.clone(),
                    observed_p95_micros: observed,
                    limit_micros: slo.max_p95_micros,
                });
            }
        }
    }
    let decision = if violations.is_empty() && report.canary_hits == 0 {
        GuardDecision::Pass
    } else {
        GuardDecision::Fail
    };
    GuardResult {
        decision,
        violations,
        regressions: Vec::new(),
    }
}

/// Return metric names whose candidate p95 regresses beyond `tolerance` of the
/// baseline p95. This is intentionally simple and deterministic: the first
/// slice establishes the measurement loop, not a statistics framework.
pub fn compare(baseline: &BenchReport, candidate: &BenchReport, tolerance: f64) -> Vec<String> {
    let mut regressions = Vec::new();
    for (name, base) in &baseline.metrics {
        let (Some(base_p95), Some(candidate_p95)) = (
            base.p95_micros,
            candidate.metrics.get(name).and_then(|m| m.p95_micros),
        ) else {
            continue;
        };
        let allowed = base_p95 * (1.0 + tolerance);
        if candidate_p95 > allowed {
            regressions.push(name.clone());
        }
    }
    regressions.sort();
    regressions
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
            "desktop_status.hot.p95".into(),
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

    #[test]
    fn guard_fails_on_slo_regression() {
        let mut guard = PerfGuard {
            canary_disk_scan_max_hits: 0,
            ..PerfGuard::default()
        };
        guard.slo.insert(
            "desktop_status.hot.p95".into(),
            Slo {
                max_p95_micros: 5_000,
                note: None,
            },
        );
        assert_eq!(
            evaluate(&report(4_000), &guard).decision,
            GuardDecision::Pass
        );
        let result = evaluate(&report(6_000), &guard);
        assert_eq!(result.decision, GuardDecision::Fail);
        assert_eq!(result.violations.len(), 1);
    }

    #[test]
    fn comparison_reports_only_regressions() {
        let baseline = report(1_000);
        let improved = report(900);
        let regressed = report(1_200);
        assert!(compare(&baseline, &improved, 0.1).is_empty());
        assert_eq!(compare(&baseline, &regressed, 0.1).len(), 1);
    }
}
