//! Isolation ratchet guard.
//!
//! Same contract as `emo-bench`'s guard: unknown fields, missing metrics, bad
//! states, and malformed files fail closed; diagnostics carry only indexes and
//! counts, never untrusted paths, keys, or input snippets.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::{
    AX_API_LINKED_CRATES, AX_GRANTED_PROCESSES, FOCUS_CAPTURE_PATHS, HOOK_INJECTION_PATHS,
    INPUT_SYNTHESIS_PATHS, IsolationReport, OUT_OF_BOUND_SESSION_PATHS, OUT_OF_BOUND_SESSIONS,
    PRIVACY_CAPTURE_PATHS, PRIVACY_SCAN_HITS, REPORT_SCHEMA_VERSION, SHARED_PROCESS_ADAPTERS,
    UNSAFE_LOG_DIRS, UNSAFE_TRACE_DIRS, UNVERIFIED_HOST_CHECKS,
};

pub const GUARD_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardDecision {
    Pass,
    Fail,
}

impl GuardDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticLimits {
    pub focus_capture_paths: u64,
    pub input_synthesis_paths: u64,
    pub hook_injection_paths: u64,
    pub privacy_capture_paths: u64,
    pub out_of_bound_session_paths: u64,
    pub ax_api_linked_crates: u64,
    pub shared_process_adapters: u64,
    pub unsafe_log_dirs: u64,
    pub unsafe_trace_dirs: u64,
    pub privacy_scan_hits: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostLimits {
    pub unverified_host_checks: u64,
    pub ax_granted_processes: u64,
    pub out_of_bound_sessions: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardProfile {
    pub static_limits: StaticLimits,
    #[serde(default)]
    pub host_limits: Option<HostLimits>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolationGuard {
    pub schema_version: u32,
    /// Keys are audit modes (`static` or `host`).
    pub profiles: std::collections::BTreeMap<String, GuardProfile>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardViolation {
    pub metric_index: usize,
    pub observed: u64,
    pub limit: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardResult {
    pub decision: GuardDecision,
    pub violations: Vec<GuardViolation>,
    pub regressions: Vec<usize>,
}

const STATIC_METRICS: [&str; 10] = [
    FOCUS_CAPTURE_PATHS,
    INPUT_SYNTHESIS_PATHS,
    HOOK_INJECTION_PATHS,
    PRIVACY_CAPTURE_PATHS,
    OUT_OF_BOUND_SESSION_PATHS,
    AX_API_LINKED_CRATES,
    SHARED_PROCESS_ADAPTERS,
    UNSAFE_LOG_DIRS,
    UNSAFE_TRACE_DIRS,
    PRIVACY_SCAN_HITS,
];

const HOST_METRICS: [&str; 3] = [
    UNVERIFIED_HOST_CHECKS,
    AX_GRANTED_PROCESSES,
    OUT_OF_BOUND_SESSIONS,
];

fn static_limit(limits: &StaticLimits, index: usize) -> u64 {
    match STATIC_METRICS[index] {
        FOCUS_CAPTURE_PATHS => limits.focus_capture_paths,
        INPUT_SYNTHESIS_PATHS => limits.input_synthesis_paths,
        HOOK_INJECTION_PATHS => limits.hook_injection_paths,
        PRIVACY_CAPTURE_PATHS => limits.privacy_capture_paths,
        OUT_OF_BOUND_SESSION_PATHS => limits.out_of_bound_session_paths,
        AX_API_LINKED_CRATES => limits.ax_api_linked_crates,
        SHARED_PROCESS_ADAPTERS => limits.shared_process_adapters,
        UNSAFE_LOG_DIRS => limits.unsafe_log_dirs,
        UNSAFE_TRACE_DIRS => limits.unsafe_trace_dirs,
        PRIVACY_SCAN_HITS => limits.privacy_scan_hits,
        _ => u64::MAX,
    }
}

fn host_limit(limits: &HostLimits, index: usize) -> u64 {
    match HOST_METRICS[index] {
        UNVERIFIED_HOST_CHECKS => limits.unverified_host_checks,
        AX_GRANTED_PROCESSES => limits.ax_granted_processes,
        OUT_OF_BOUND_SESSIONS => limits.out_of_bound_sessions,
        _ => u64::MAX,
    }
}

/// Load a guard with fixed diagnostics. Serde errors contain unknown field
/// names and other untrusted snippets, so only line/column are reported.
pub fn load_guard(path: &Path) -> Result<IsolationGuard> {
    let bytes = std::fs::read(path).map_err(|_| anyhow::anyhow!("could not read guard file"))?;
    let guard: IsolationGuard = serde_json::from_slice(&bytes).map_err(|error| {
        anyhow::anyhow!(
            "invalid guard file at line {} column {}",
            error.line(),
            error.column()
        )
    })?;
    if guard.schema_version != GUARD_SCHEMA_VERSION {
        bail!("unsupported isolation guard schema version");
    }
    for (index, name) in guard.profiles.keys().enumerate() {
        if name != "static" && name != "host" {
            bail!("unknown guard profile at index {index}");
        }
    }
    Ok(guard)
}

fn validate_report(report: &IsolationReport) -> Result<()> {
    if report.schema_version != REPORT_SCHEMA_VERSION {
        bail!("unsupported isolation report schema version");
    }
    if report.privacy_scan != "pass" {
        bail!("privacy scan did not pass");
    }
    for (index, check) in report.checks.values().enumerate() {
        if check.status == crate::model::CheckStatus::Violation {
            bail!("isolation check violation at index {index}");
        }
    }
    Ok(())
}

/// Evaluate a report against its mode's profile. Host metrics are required in
/// host mode and deliberately not required in static mode; the profile that
/// applies is explicit, never inferred from whichever metrics happen to exist.
pub fn evaluate(report: &IsolationReport, guard: &IsolationGuard) -> Result<GuardResult> {
    validate_report(report)?;
    let profile = guard
        .profiles
        .get(report.mode.as_str())
        .ok_or_else(|| anyhow::anyhow!("guard profile is not configured for this mode"))?;
    let mut violations = Vec::new();
    for (index, name) in STATIC_METRICS.iter().enumerate() {
        let observed = report.metrics.get(*name).ok_or_else(|| {
            anyhow::anyhow!("required isolation metric at index {index} is missing")
        })?;
        let limit = static_limit(&profile.static_limits, index);
        if *observed > limit {
            violations.push(GuardViolation {
                metric_index: index,
                observed: *observed,
                limit,
            });
        }
    }
    if report.mode == crate::model::AuditMode::Host {
        let limits = profile
            .host_limits
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("host limits are missing from the guard profile"))?;
        for (offset, name) in HOST_METRICS.iter().enumerate() {
            let index = STATIC_METRICS.len() + offset;
            let observed = report.metrics.get(*name).ok_or_else(|| {
                anyhow::anyhow!("required isolation metric at index {index} is missing")
            })?;
            let limit = host_limit(limits, offset);
            if *observed > limit {
                violations.push(GuardViolation {
                    metric_index: index,
                    observed: *observed,
                    limit,
                });
            }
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

/// Ratchet comparison for committed baselines. Isolation metrics are all
/// "lower is better": any increase fails without a tolerance, and mismatched
/// key sets or privacy states fail closed. Diagnostics use indexes only.
pub fn compare(baseline: &IsolationReport, candidate: &IsolationReport) -> Result<Vec<usize>> {
    validate_report(baseline)?;
    validate_report(candidate)?;
    if baseline.mode != candidate.mode {
        bail!("isolation baseline mode mismatch");
    }
    if baseline.metrics.is_empty() || candidate.metrics.is_empty() {
        bail!("isolation metric maps must not be empty");
    }
    let baseline_keys: BTreeSet<&String> = baseline.metrics.keys().collect();
    let candidate_keys: BTreeSet<&String> = candidate.metrics.keys().collect();
    if baseline_keys != candidate_keys {
        bail!("isolation baseline metric key mismatch");
    }
    let mut regressions = Vec::new();
    for (index, (name, base)) in baseline.metrics.iter().enumerate() {
        let observed = candidate
            .metrics
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("candidate metric at index {index} is missing"))?;
        if observed > base {
            regressions.push(index);
        }
    }
    Ok(regressions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AuditMode, Check, CheckStatus, EvidenceGrade, IsolationReport};

    /// A clean report matching the measured 2026-12-09 state: the daemon no
    /// longer links a GUI adapter, so both debt metrics are 0 and the
    /// boundary checks pass.
    fn report() -> IsolationReport {
        let mut report = IsolationReport::new(AuditMode::Static);
        report.privacy_scan = "pass".into();
        for name in STATIC_METRICS {
            report.set_metric(name, 0);
        }
        report.set_check(
            "process_boundary",
            Check::new(
                CheckStatus::Pass,
                EvidenceGrade::Code,
                "process-boundary-separated",
                "No GUI adapter is linked into the daemon",
            ),
        );
        report.set_check(
            "session_paths",
            Check::new(
                CheckStatus::Pass,
                EvidenceGrade::Code,
                "session-paths-dedicated",
                "No GUI adapter is reachable from a non-host process",
            ),
        );
        report
    }

    fn guard() -> IsolationGuard {
        let bytes = include_str!("../../../docs/isolation/isolation-guard.json");
        serde_json::from_str(bytes).unwrap()
    }

    #[test]
    fn committed_guard_loads_and_passes_a_clean_report() {
        let loaded = guard();
        assert_eq!(
            evaluate(&report(), &loaded).unwrap().decision,
            GuardDecision::Pass
        );
    }

    #[test]
    fn tightened_debt_limits_reject_a_reintroduced_gui_adapter() {
        let loaded = guard();
        let static_limits = &loaded.profiles.get("static").unwrap().static_limits;
        assert_eq!(static_limits.shared_process_adapters, 0);
        assert_eq!(static_limits.out_of_bound_session_paths, 0);

        // The clean report passes, so a failure below is caused by the
        // reintroduced dependency and not by the fixture itself.
        let mut candidate = report();
        candidate.set_metric(SHARED_PROCESS_ADAPTERS, 1);
        let result = evaluate(&candidate, &loaded).unwrap();
        assert_eq!(result.decision, GuardDecision::Fail);
        assert_eq!(result.violations[0].metric_index, 6);
        assert_eq!(result.violations[0].observed, 1);
        assert_eq!(result.violations[0].limit, 0);

        let mut candidate = report();
        candidate.set_metric(OUT_OF_BOUND_SESSION_PATHS, 1);
        let result = evaluate(&candidate, &loaded).unwrap();
        assert_eq!(result.decision, GuardDecision::Fail);
        assert_eq!(result.violations[0].metric_index, 4);
        assert_eq!(result.violations[0].observed, 1);
        assert_eq!(result.violations[0].limit, 0);
    }

    #[test]
    fn tightened_debt_limits_are_zero_in_the_host_profile_too() {
        let loaded = guard();
        let host_limits = &loaded.profiles.get("host").unwrap().static_limits;
        assert_eq!(host_limits.shared_process_adapters, 0);
        assert_eq!(host_limits.out_of_bound_session_paths, 0);
    }

    #[test]
    fn guard_fails_when_a_limit_is_exceeded() {
        let mut candidate = report();
        candidate.set_metric(FOCUS_CAPTURE_PATHS, 1);
        let result = evaluate(&candidate, &guard()).unwrap();
        assert_eq!(result.decision, GuardDecision::Fail);
        assert_eq!(result.violations[0].metric_index, 0);
    }

    #[test]
    fn guard_reports_only_indexes_for_missing_metrics() {
        let mut candidate = report();
        candidate.metrics.remove(FOCUS_CAPTURE_PATHS);
        let error = evaluate(&candidate, &guard()).unwrap_err().to_string();
        assert!(error.contains("index 0"));
        assert!(!error.contains(FOCUS_CAPTURE_PATHS));
    }

    #[test]
    fn guard_rejects_host_mode_without_host_limits() {
        let mut candidate = report();
        candidate.mode = AuditMode::Host;
        candidate.host.scope = "host".into();
        for name in HOST_METRICS {
            candidate.set_metric(name, 0);
        }
        let mut loaded = guard();
        loaded.profiles.get_mut("host").unwrap().host_limits = None;
        let error = evaluate(&candidate, &loaded).unwrap_err().to_string();
        assert!(error.contains("host limits"));
    }

    #[test]
    fn guard_rejects_non_passing_privacy_state() {
        let mut candidate = report();
        candidate.privacy_scan = "not-scanned".into();
        assert!(evaluate(&candidate, &guard()).is_err());
    }

    #[test]
    fn guard_config_denies_unknown_fields() {
        let error = serde_json::from_str::<IsolationGuard>(
            r#"{"schema_version":1,"profiles":{},"extra":1}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown field"));
    }

    #[test]
    fn any_metric_increase_is_a_ratchet_regression() {
        let baseline = report();
        let mut candidate = report();
        candidate.set_metric(SHARED_PROCESS_ADAPTERS, 2);
        let regressions = compare(&baseline, &candidate).unwrap();
        assert_eq!(regressions.len(), 1);
        assert_eq!(compare(&baseline, &baseline).unwrap().len(), 0);
    }

    #[test]
    fn comparison_rejects_key_mismatch_without_echoing_keys() {
        let mut baseline = report();
        baseline.metrics.insert("private-message-key".into(), 0);
        let error = compare(&baseline, &report()).unwrap_err().to_string();
        assert!(error.contains("key mismatch"));
        assert!(!error.contains("private-message-key"));
    }

    #[test]
    fn guard_result_serializes_without_body_keys() {
        let result = GuardResult {
            decision: GuardDecision::Fail,
            violations: vec![GuardViolation {
                metric_index: 0,
                observed: 1,
                limit: 0,
            }],
            regressions: Vec::new(),
        };
        let bytes = serde_json::to_vec(&result).unwrap();
        assert!(
            !crate::privacy::scan_bytes(&bytes, &[], true)
                .iter()
                .any(|finding| finding.kind == "body-shaped-key")
        );
    }
}
