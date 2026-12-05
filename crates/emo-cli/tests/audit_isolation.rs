use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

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

fn private_home(root: &Path) -> PathBuf {
    let home = root.join("emo-home");
    fs::create_dir(&home).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    }
    home
}

fn emo() -> Command {
    Command::new(env!("CARGO_BIN_EXE_emo"))
}

#[test]
fn audit_emits_metadata_only_json_and_does_not_touch_the_source_tree() {
    let temp = tempfile::tempdir().unwrap();
    let source_root = temp.path().join("private-source");
    fs::create_dir(&source_root).unwrap();
    fixture(&source_root, "pub fn safe() {}\n");
    let home = private_home(temp.path());
    let out = temp.path().join("report.json");
    let before = fs::read_to_string(source_root.join("crates/demo/src/lib.rs")).unwrap();

    let output = emo()
        .arg("--home")
        .arg(&home)
        .args(["audit", "isolation", "--source-root"])
        .arg(&source_root)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rendered = String::from_utf8_lossy(&output.stdout);
    let report: Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(report["mode"], "static");
    assert_eq!(report["privacy_scan"], "pass");
    assert_eq!(report["metrics"]["focus_capture_paths"], 0);
    assert_eq!(report["guard_decision"], Value::Null);
    assert!(!rendered.contains(source_root.to_str().unwrap()));
    assert!(!rendered.contains(home.to_str().unwrap()));
    assert_eq!(
        fs::read_to_string(source_root.join("crates/demo/src/lib.rs")).unwrap(),
        before
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(out).unwrap()).unwrap(),
        report
    );
}

#[test]
fn guard_failure_does_not_echo_untrusted_source_paths() {
    let temp = tempfile::tempdir().unwrap();
    let source_root = temp.path().join("private-source");
    fs::create_dir(&source_root).unwrap();
    fixture(
        &source_root,
        "pub fn bad() { unsafe { CGEventPost(std::ptr::null()); } }\n",
    );
    let home = private_home(temp.path());

    let output = emo()
        .arg("--home")
        .arg(&home)
        .args(["audit", "isolation", "--source-root"])
        .arg(&source_root)
        .arg("--guard")
        .arg(workspace_root().join("docs/isolation/isolation-guard.json"))
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("isolation check violation"));
    assert!(!stderr.contains(source_root.to_str().unwrap()));
    assert!(!stderr.contains("CGEventPost"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("CGEventPost"));
}

#[test]
fn committed_workspace_passes_guard_and_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let home = private_home(temp.path());
    let root = workspace_root();

    let output = emo()
        .arg("--home")
        .arg(&home)
        .args(["audit", "isolation", "--guard"])
        .arg(root.join("docs/isolation/isolation-guard.json"))
        .arg("--baseline")
        .arg(root.join("docs/isolation/isolation.baseline.json"))
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["guard_decision"], "pass");
    assert_eq!(report["metrics"]["privacy_scan_hits"], 0);
}

#[test]
fn host_mode_fails_closed_without_owner_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let source_root = temp.path().join("source");
    fs::create_dir(&source_root).unwrap();
    fixture(&source_root, "pub fn safe() {}\n");
    let home = private_home(temp.path());

    let observation = emo()
        .arg("--home")
        .arg(&home)
        .args(["audit", "isolation", "--mode", "host", "--source-root"])
        .arg(&source_root)
        .env_remove("EMO_ISOLATION_SESSION_ID")
        .env_remove("EMO_ISOLATION_HOST_UNLOCK_ATTESTED")
        .env_remove("EMO_ISOLATION_HOST_SHARED_WITH_MAIN")
        .env_remove("EMO_ISOLATION_HOST_READY")
        .env_remove("EMO_ISOLATION_HOST_RECOVERY")
        .output()
        .unwrap();
    assert!(!observation.status.success());
    let stderr = String::from_utf8_lossy(&observation.stderr);
    assert!(stderr.contains("isolation guard failed"), "{stderr}");
    assert!(!stderr.contains(source_root.to_str().unwrap()));
    let report: Value = serde_json::from_slice(&observation.stdout).unwrap();
    assert_eq!(report["mode"], "host");
    assert_eq!(report["guard_decision"], "fail");
    assert!(
        report["metrics"]["unverified_host_checks"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(
        report["checks"]["host_readiness"]["evidence"],
        "not-verified"
    );
    assert_eq!(report["checks"]["host_recovery"]["status"], "unverified");

    let gated = emo()
        .arg("--home")
        .arg(&home)
        .args(["audit", "isolation", "--mode", "host", "--source-root"])
        .arg(&source_root)
        .arg("--guard")
        .arg(workspace_root().join("docs/isolation/isolation-guard.json"))
        .env_remove("EMO_ISOLATION_SESSION_ID")
        .env_remove("EMO_ISOLATION_HOST_UNLOCK_ATTESTED")
        .env_remove("EMO_ISOLATION_HOST_SHARED_WITH_MAIN")
        .env_remove("EMO_ISOLATION_HOST_READY")
        .env_remove("EMO_ISOLATION_HOST_RECOVERY")
        .output()
        .unwrap();
    assert!(!gated.status.success());
    let stderr = String::from_utf8_lossy(&gated.stderr);
    assert!(
        stderr.contains("isolation guard failed") || stderr.contains("required isolation metric")
    );
    assert!(!stderr.contains(source_root.to_str().unwrap()));
}
