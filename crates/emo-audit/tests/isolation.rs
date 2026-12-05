use std::fs;
use std::path::Path;

use emo_audit::guard;
use emo_audit::model::FOCUS_CAPTURE_PATHS;
use emo_audit::{AuditOptions, execute};
use serde_json::Value;

fn fixture(root: &Path, source: &str) {
    let crate_dir = root.join("crates/demo/src");
    fs::create_dir_all(&crate_dir).unwrap();
    fs::write(crate_dir.join("lib.rs"), source).unwrap();
    fs::write(
        root.join("crates/demo/Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
}

fn private_home(root: &Path) -> std::path::PathBuf {
    let home = root.join("emo-home");
    fs::create_dir(&home).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    }
    home
}

fn workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

#[test]
fn report_flags_forbidden_focus_path_without_echoing_source() {
    let temp = tempfile::tempdir().unwrap();
    let source_root = temp.path().join("private-source");
    fs::create_dir(&source_root).unwrap();
    fixture(
        &source_root,
        "pub fn focus() { unsafe { SetForegroundWindow(std::ptr::null_mut()); } }\n",
    );
    let home = private_home(temp.path());
    let out = temp.path().join("report.json");

    let outcome = execute(AuditOptions {
        source_root: Some(source_root.clone()),
        emo_home: Some(home.clone()),
        out: Some(out.clone()),
        fail_on_violation: true,
        ..AuditOptions::default()
    })
    .unwrap();

    assert!(outcome.blocking);
    assert_eq!(outcome.report.metric(FOCUS_CAPTURE_PATHS), 1);
    assert_eq!(outcome.report.guard_decision.as_deref(), Some("fail"));
    let bytes = fs::read(out).unwrap();
    let rendered = String::from_utf8(bytes).unwrap();
    let report: Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(report["mode"], "static");
    assert_eq!(report["privacy_scan"], "pass");
    assert!(!rendered.contains("SetForegroundWindow"));
    assert!(!rendered.contains(source_root.to_str().unwrap()));
    assert!(!rendered.contains(home.to_str().unwrap()));
    assert!(report.get("body").is_none());
    assert!(report.get("text").is_none());
    assert!(report.get("content").is_none());
    assert!(report.get("payload").is_none());
}

#[test]
fn malformed_guard_diagnostics_do_not_echo_untrusted_input() {
    let temp = tempfile::tempdir().unwrap();
    let guard_path = temp.path().join("private-marker.json");
    fs::write(
        &guard_path,
        r#"{"schema_version":1,"profiles":{},"private-marker":true}"#,
    )
    .unwrap();
    let error = guard::load_guard(&guard_path).unwrap_err().to_string();
    assert!(error.contains("line 1 column"));
    assert!(!error.contains("private-marker"));
    assert!(!error.contains(guard_path.to_str().unwrap()));
}

#[cfg(unix)]
#[test]
fn guard_rejects_a_non_private_explicit_trace_directory() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let source_root = temp.path().join("source");
    fs::create_dir(&source_root).unwrap();
    fixture(&source_root, "pub fn safe() {}\n");
    let home = private_home(temp.path());
    let trace = temp.path().join("trace");
    fs::create_dir(&trace).unwrap();
    fs::set_permissions(&trace, fs::Permissions::from_mode(0o755)).unwrap();

    let error = execute(AuditOptions {
        source_root: Some(source_root),
        emo_home: Some(home),
        trace_dir: Some(trace.clone()),
        guard: Some(workspace_root().join("docs/isolation/isolation-guard.json")),
        ..AuditOptions::default()
    })
    .unwrap_err()
    .to_string();

    assert!(error.contains("isolation check violation"));
    assert!(!error.contains(trace.to_str().unwrap()));
}

#[test]
fn static_mode_does_not_pretend_host_checks_passed() {
    let temp = tempfile::tempdir().unwrap();
    let source_root = temp.path().join("source");
    fs::create_dir(&source_root).unwrap();
    fixture(&source_root, "pub fn safe() {}\n");
    let home = private_home(temp.path());
    let outcome = execute(AuditOptions {
        source_root: Some(source_root),
        emo_home: Some(home),
        ..AuditOptions::default()
    })
    .unwrap();
    let report: Value = serde_json::to_value(&outcome.report).unwrap();
    assert_eq!(report["mode"], "static");
    assert_eq!(report["checks"]["host_session"]["status"], "not_applicable");
    assert_eq!(report["checks"]["host_unlock"]["status"], "not_applicable");
    assert_eq!(
        report["checks"]["ax_permission_scope"]["status"],
        "not_applicable"
    );
    assert_eq!(
        report["checks"]["host_readiness"]["status"],
        "not_applicable"
    );
    assert_eq!(
        report["checks"]["host_recovery"]["status"],
        "not_applicable"
    );
    assert_eq!(report["guard_decision"], Value::Null);
}

#[test]
fn committed_workspace_matches_static_guard_and_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let home = private_home(temp.path());
    let root = workspace_root();
    let outcome = execute(AuditOptions {
        source_root: Some(root.clone()),
        emo_home: Some(home),
        guard: Some(root.join("docs/isolation/isolation-guard.json")),
        baseline: Some(root.join("docs/isolation/isolation.baseline.json")),
        ..AuditOptions::default()
    })
    .unwrap();
    assert!(!outcome.blocking);
    assert_eq!(outcome.report.guard_decision.as_deref(), Some("pass"));
}
