//! Explicit, read-only host probes.
//!
//! These probes never request focus, synthesize input, unlock a session, or
//! change TCC state. When the platform or owner cannot provide proof, the
//! result is `unverified` and the host guard fails closed.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use crate::model::{AX_GRANTED_PROCESSES, OUT_OF_BOUND_SESSIONS, UNVERIFIED_HOST_CHECKS};
use crate::model::{Check, CheckStatus, EvidenceGrade};

pub const HOST_SESSION: &str = "host_session";
pub const HOST_UNLOCK: &str = "host_unlock";
pub const AX_PERMISSION_SCOPE: &str = "ax_permission_scope";
pub const SESSION_BOUNDARY: &str = "session_boundary";
pub const HOST_READINESS: &str = "host_readiness";
pub const HOST_RECOVERY: &str = "host_recovery";

#[derive(Debug, Clone, Default)]
pub struct HostFindings {
    pub checks: BTreeMap<String, Check>,
    pub ax_granted_processes: Option<u64>,
    pub out_of_bound_sessions: u64,
}

fn env_flag(name: &str) -> Option<bool> {
    match std::env::var(name) {
        Ok(value) if value == "1" => Some(true),
        Ok(value) if value == "0" => Some(false),
        _ => None,
    }
}

fn session_present(session: &str) -> Option<bool> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let output = Command::new("launchctl")
        .args(["print", session])
        .output()
        .ok()?;
    Some(output.status.success())
}

fn ax_grant_count() -> Option<u64> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let database = home
        .join("Library")
        .join("Application Support")
        .join("com.apple.TCC")
        .join("TCC.db");
    let uri = format!("file:{}?mode=ro", database.display());
    let output = Command::new("sqlite3")
        .arg(uri)
        .arg("SELECT COUNT(*) FROM access WHERE service = 'Accessibility' AND allowed = 1;")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    text.trim().parse::<u64>().ok()
}

/// Run all read-only host probes. Every check carries a stable category and a
/// fixed summary; no command output, path, or environment value is rendered.
pub fn probe() -> HostFindings {
    let mut findings = HostFindings::default();
    let session = std::env::var("EMO_ISOLATION_SESSION_ID").ok();
    let session_check = match session.as_deref() {
        None => Check::new(
            CheckStatus::Unverified,
            EvidenceGrade::NotVerified,
            "host-session-unavailable",
            "No isolation session id was supplied; host session is unverified",
        ),
        Some(id) => match session_present(id) {
            Some(true) => Check::new(
                CheckStatus::Pass,
                EvidenceGrade::Observation,
                "host-session-present",
                "Declared isolation session was observed read-only",
            ),
            Some(false) => Check::new(
                CheckStatus::Violation,
                EvidenceGrade::Observation,
                "host-session-missing",
                "Declared isolation session was not observed",
            ),
            None => Check::new(
                CheckStatus::Unverified,
                EvidenceGrade::NotVerified,
                "host-session-unsupported",
                "Host session probe is unavailable on this platform",
            ),
        },
    };
    let session_ok = session_check.status == CheckStatus::Pass;
    findings.checks.insert(HOST_SESSION.into(), session_check);

    let unlock = match env_flag("EMO_ISOLATION_HOST_UNLOCK_ATTESTED") {
        Some(true) => Check::new(
            CheckStatus::Pass,
            EvidenceGrade::OwnerAttestation,
            "host-unlock-attested",
            "Owner attested an unlocked isolated host; not platform-verified",
        ),
        Some(false) => Check::new(
            CheckStatus::Violation,
            EvidenceGrade::OwnerAttestation,
            "host-unlock-denied",
            "Owner reported a locked or unusable isolated host",
        ),
        None => Check::new(
            CheckStatus::Unverified,
            EvidenceGrade::NotVerified,
            "host-unlock-unverified",
            "No unlock attestation was supplied; emo never bypasses a lock",
        ),
    };
    let unlock_ok = unlock.status == CheckStatus::Pass;
    findings.checks.insert(HOST_UNLOCK.into(), unlock);

    findings.ax_granted_processes = ax_grant_count();
    let ax_check = match findings.ax_granted_processes {
        Some(count) => Check::new(
            if count > 1 {
                CheckStatus::Degraded
            } else {
                CheckStatus::Pass
            },
            EvidenceGrade::Observation,
            "ax-grants-observed",
            "Accessibility grant count was observed read-only; client identities are not rendered",
        ),
        None => Check::new(
            CheckStatus::Unverified,
            EvidenceGrade::NotVerified,
            "ax-grants-unavailable",
            "Accessibility grant scope could not be observed read-only",
        ),
    };
    findings.checks.insert(AX_PERMISSION_SCOPE.into(), ax_check);

    let shared = env_flag("EMO_ISOLATION_HOST_SHARED_WITH_MAIN");
    findings.out_of_bound_sessions = u64::from(shared == Some(true));
    let boundary_check = match shared {
        Some(false) => Check::new(
            CheckStatus::Pass,
            EvidenceGrade::OwnerAttestation,
            "session-boundary-dedicated",
            "Owner attested a dedicated isolation session",
        ),
        Some(true) => Check::new(
            CheckStatus::Violation,
            EvidenceGrade::OwnerAttestation,
            "session-boundary-shared",
            "Isolation host shares the owner's interactive desktop",
        ),
        None => Check::new(
            CheckStatus::Unverified,
            EvidenceGrade::NotVerified,
            "session-boundary-unverified",
            "No session-boundary attestation was supplied",
        ),
    };
    findings
        .checks
        .insert(SESSION_BOUNDARY.into(), boundary_check);

    let ready = match env_flag("EMO_ISOLATION_HOST_READY") {
        Some(false) => Check::new(
            CheckStatus::Violation,
            EvidenceGrade::OwnerAttestation,
            "host-not-ready",
            "Owner reported an isolation host that is not ready",
        ),
        Some(true) if session_ok && unlock_ok => Check::new(
            CheckStatus::Pass,
            EvidenceGrade::OwnerAttestation,
            "host-ready-attested",
            "Owner attested readiness with session and unlock evidence",
        ),
        Some(true) => Check::new(
            CheckStatus::Unverified,
            EvidenceGrade::NotVerified,
            "host-ready-incomplete",
            "Readiness attestation lacks session or unlock evidence",
        ),
        None => Check::new(
            CheckStatus::Unverified,
            EvidenceGrade::NotVerified,
            "host-ready-unverified",
            "No isolation host readiness attestation was supplied",
        ),
    };
    findings.checks.insert(HOST_READINESS.into(), ready);

    let recovery = match std::env::var("EMO_ISOLATION_HOST_RECOVERY").as_deref() {
        Ok("ready") | Ok("recovering") => Check::new(
            CheckStatus::Pass,
            EvidenceGrade::OwnerAttestation,
            "host-recovery-attested",
            "Owner attested a known recovery state",
        ),
        Ok("failed") => Check::new(
            CheckStatus::Violation,
            EvidenceGrade::OwnerAttestation,
            "host-recovery-failed",
            "Owner reported a failed isolation host recovery",
        ),
        _ => Check::new(
            CheckStatus::Unverified,
            EvidenceGrade::NotVerified,
            "host-recovery-unverified",
            "No isolation host recovery state was supplied",
        ),
    };
    findings.checks.insert(HOST_RECOVERY.into(), recovery);
    findings
}

impl HostFindings {
    pub fn metric(&self, name: &str) -> Option<u64> {
        match name {
            AX_GRANTED_PROCESSES => self.ax_granted_processes,
            OUT_OF_BOUND_SESSIONS => Some(self.out_of_bound_sessions),
            UNVERIFIED_HOST_CHECKS => Some(
                self.checks
                    .values()
                    .filter(|check| check.status == CheckStatus::Unverified)
                    .count() as u64,
            ),
            _ => None,
        }
    }
}
