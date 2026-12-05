//! Read-only isolation audit and guard for emo.
//!
//! The offline profile inspects source paths and private directory metadata;
//! the host profile adds explicit read-only macOS observations. Neither mode
//! changes TCC state, unlocks a session, synthesizes input, or takes focus.

pub mod guard;
pub mod host;
pub mod model;
pub mod permissions;
pub mod privacy;
pub mod source;

use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::guard::{GuardDecision, GuardResult};
use crate::model::{
    AX_API_LINKED_CRATES, AX_GRANTED_PROCESSES, AuditMode, Check, CheckStatus, EvidenceGrade,
    FOCUS_CAPTURE_PATHS, HOOK_INJECTION_PATHS, INPUT_SYNTHESIS_PATHS, IsolationReport,
    OUT_OF_BOUND_SESSION_PATHS, OUT_OF_BOUND_SESSIONS, PRIVACY_CAPTURE_PATHS, PRIVACY_SCAN_HITS,
    SHARED_PROCESS_ADAPTERS, UNSAFE_LOG_DIRS, UNSAFE_TRACE_DIRS, UNVERIFIED_HOST_CHECKS,
};

#[derive(Debug, Clone)]
pub struct AuditOptions {
    pub mode: AuditMode,
    /// Root of the repository to inspect. Defaults to the workspace containing
    /// emo-audit; tests pass an isolated fixture tree.
    pub source_root: Option<PathBuf>,
    pub emo_home: Option<PathBuf>,
    pub trace_dir: Option<PathBuf>,
    pub guard: Option<PathBuf>,
    pub baseline: Option<PathBuf>,
    pub out: Option<PathBuf>,
    /// Make an ungated static run blocking on violations. Host mode always
    /// blocks when required host evidence is unverified.
    pub fail_on_violation: bool,
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            mode: AuditMode::Static,
            source_root: None,
            emo_home: None,
            trace_dir: None,
            guard: None,
            baseline: None,
            out: None,
            fail_on_violation: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AuditOutcome {
    pub report: IsolationReport,
    pub blocking: bool,
}

fn source_check(metric: u64, category: &str, summary: &str) -> Check {
    if metric == 0 {
        Check::new(CheckStatus::Pass, EvidenceGrade::Code, category, summary)
    } else {
        Check::new(
            CheckStatus::Violation,
            EvidenceGrade::Code,
            category,
            "Forbidden behavior path found in source",
        )
    }
}

fn collect(options: &AuditOptions) -> Result<IsolationReport> {
    let mut report = IsolationReport::new(options.mode);
    let root = options.source_root.clone().unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from("../.."))
    });
    let sources = source::inspect(&root)?;
    report.set_metric(PRIVACY_SCAN_HITS, 0);
    report.set_metric(FOCUS_CAPTURE_PATHS, sources.focus_capture_paths);
    report.set_metric(INPUT_SYNTHESIS_PATHS, sources.input_synthesis_paths);
    report.set_metric(HOOK_INJECTION_PATHS, sources.hook_injection_paths);
    report.set_metric(PRIVACY_CAPTURE_PATHS, sources.privacy_capture_paths);
    report.set_metric(AX_API_LINKED_CRATES, sources.ax_api_linked_crates);
    report.set_metric(SHARED_PROCESS_ADAPTERS, sources.shared_process_adapters);
    report.set_metric(
        OUT_OF_BOUND_SESSION_PATHS,
        sources.out_of_bound_session_paths,
    );

    report.set_check(
        "focus_paths",
        source_check(
            sources.focus_capture_paths,
            "focus-paths",
            "No focus-capture path found in source",
        ),
    );
    report.set_check(
        "input_paths",
        source_check(
            sources.input_synthesis_paths,
            "input-paths",
            "No keyboard or mouse synthesis path found in source",
        ),
    );
    report.set_check(
        "hook_paths",
        source_check(
            sources.hook_injection_paths,
            "hook-paths",
            "No hook or injection path found in source",
        ),
    );
    report.set_check(
        "privacy_capture_paths",
        source_check(
            sources.privacy_capture_paths,
            "privacy-capture-paths",
            "No screenshot or clipboard capture path found in source",
        ),
    );
    report.set_check(
        "ax_api_surface",
        source_check(
            sources.ax_api_linked_crates.saturating_sub(1),
            "ax-api-surface",
            "Accessibility API is linked by the designated adapter only",
        ),
    );
    report.set_check(
        "process_boundary",
        if sources.shared_process_adapters == 0 {
            Check::new(
                CheckStatus::Pass,
                EvidenceGrade::Code,
                "process-boundary-separated",
                "No GUI adapter is linked into the daemon",
            )
        } else {
            Check::new(
                CheckStatus::Degraded,
                EvidenceGrade::Code,
                "process-boundary-shared",
                "Known debt: a GUI adapter is linked into the daemon and is ratcheted",
            )
        },
    );
    report.set_check(
        "session_paths",
        if sources.out_of_bound_session_paths == 0 {
            Check::new(
                CheckStatus::Pass,
                EvidenceGrade::Code,
                "session-paths-dedicated",
                "No GUI adapter is reachable from a non-host process",
            )
        } else {
            Check::new(
                CheckStatus::Degraded,
                EvidenceGrade::Config,
                "session-paths-shared",
                "Known debt: a GUI adapter is reachable from a non-host process",
            )
        },
    );

    let permissions =
        permissions::inspect(options.emo_home.as_deref(), options.trace_dir.as_deref());
    report.set_metric(UNSAFE_LOG_DIRS, permissions.unsafe_log_dirs);
    report.set_metric(UNSAFE_TRACE_DIRS, permissions.unsafe_trace_dirs);
    for (name, check) in permissions.checks {
        report.set_check(&name, check);
    }

    match options.mode {
        AuditMode::Static => {
            for name in [
                host::HOST_SESSION,
                host::HOST_UNLOCK,
                host::AX_PERMISSION_SCOPE,
                host::SESSION_BOUNDARY,
                host::HOST_READINESS,
                host::HOST_RECOVERY,
            ] {
                report.set_check(
                    name,
                    Check::new(
                        CheckStatus::NotApplicable,
                        EvidenceGrade::NotExecuted,
                        "host-probe-not-requested",
                        "Static audit does not claim to observe a GUI host",
                    ),
                );
            }
        }
        AuditMode::Host => {
            let probes = host::probe();
            let unverified = probes
                .checks
                .values()
                .filter(|check| check.status == CheckStatus::Unverified)
                .count() as u64;
            report.set_metric(UNVERIFIED_HOST_CHECKS, unverified);
            report.set_metric(OUT_OF_BOUND_SESSIONS, probes.out_of_bound_sessions);
            if let Some(count) = probes.ax_granted_processes {
                report.set_metric(AX_GRANTED_PROCESSES, count);
            }
            for (name, check) in probes.checks {
                report.set_check(&name, check);
            }
        }
    }
    Ok(report)
}

/// Check the serialized report before any guard sees it.
fn verify_privacy(report: &mut IsolationReport) -> Result<bool> {
    let canaries = privacy::canaries();
    if privacy::report_is_clean(&report, &canaries)? {
        report.privacy_scan = "pass".into();
        Ok(true)
    } else {
        report.privacy_scan = "fail".into();
        Ok(false)
    }
}

/// Run the audit, evaluate an optional guard and committed baseline, scan and
/// optionally write the report, and return whether the caller must exit non-zero.
pub fn execute(options: AuditOptions) -> Result<AuditOutcome> {
    let mut report = collect(&options)?;
    if !verify_privacy(&mut report)? {
        bail!("privacy scan did not pass");
    }

    let mut result = GuardResult {
        decision: GuardDecision::Pass,
        violations: Vec::new(),
        regressions: Vec::new(),
    };
    let gating = options.guard.is_some()
        || options.baseline.is_some()
        || options.fail_on_violation
        || report.has_violation()
        || report.has_unverified_host_checks();

    if let Some(path) = options.guard.as_deref() {
        let guard = guard::load_guard(path)?;
        result = guard::evaluate(&report, &guard)?;
    }
    if let Some(path) = options.baseline.as_deref() {
        let baseline = model::load_report(path)?;
        result.regressions = guard::compare(&baseline, &report)?;
    }
    if !result.violations.is_empty() || !result.regressions.is_empty() {
        result.decision = GuardDecision::Fail;
    }
    if gating && (report.has_violation() || report.has_unverified_host_checks()) {
        result.decision = GuardDecision::Fail;
    }
    report.guard_decision = gating.then(|| result.decision.as_str().to_owned());

    // A guard decision is itself part of the emitted artifact: re-scan after
    // it is set so no later field can introduce a body-shaped key or canary.
    if !verify_privacy(&mut report)? {
        bail!("privacy scan did not pass");
    }
    report.set_metric(PRIVACY_SCAN_HITS, 0);

    if let Some(path) = options.out.as_deref() {
        report.write_json(path)?;
        let bytes =
            std::fs::read(path).map_err(|_| anyhow::anyhow!("could not read written report"))?;
        if !privacy::scan_bytes(&bytes, &privacy::canaries(), true).is_empty() {
            report.privacy_scan = "fail".into();
            bail!("privacy scan did not pass");
        }
    }

    let blocking = gating && result.decision == GuardDecision::Fail;
    Ok(AuditOutcome { report, blocking })
}
