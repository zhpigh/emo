use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_emo-bench")
}

fn recipe_args(recipe: &str) -> Vec<String> {
    let output = Command::new("just")
        .args(["--dry-run", recipe])
        .current_dir(repo_root())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "just --dry-run {recipe} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dry_run = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    let command = dry_run
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("cargo run -p emo-bench -- "))
        .unwrap_or_else(|| panic!("could not find emo-bench command for {recipe}: {dry_run}"));
    assert!(
        !command.contains("--guard"),
        "{recipe} must not request the full five-tools guard for a status scenario"
    );
    command.split_whitespace().map(str::to_owned).collect()
}

fn set_option(args: &mut [String], option: &str, value: &str) {
    let index = args
        .iter()
        .position(|arg| arg == option)
        .unwrap_or_else(|| panic!("recipe is missing {option}"));
    args[index + 1] = value.to_owned();
}

fn run(args: &[String]) -> Output {
    Command::new(binary())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

fn assert_recipe_succeeds(recipe: &str, expected_mode: &str) {
    let temp = tempfile::tempdir().unwrap();
    let report = temp.path().join("report.json");
    let mut args = recipe_args(recipe);
    set_option(&mut args, "--samples", "1");
    set_option(&mut args, "--out", report.to_str().unwrap());

    let output = run(&args);
    assert!(
        output.status.success(),
        "{recipe} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("guard decision: skipped"),
        "{recipe} did not report the skipped default guard: {stdout}"
    );
    let value: Value = serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert_eq!(value["mode"], expected_mode);
    assert_eq!(value["scenario"], "status");
    let metrics = value["metrics"].as_object().unwrap();
    assert_eq!(metrics.len(), 1);
    assert!(metrics.contains_key("desktop_status(hot)"));
}

#[test]
fn bench_online_recipe_skips_full_guard_for_status_scenario() {
    assert_recipe_succeeds("bench-online", "online");
}

#[test]
fn bench_e2e_recipe_skips_full_guard_for_status_scenario() {
    assert_recipe_succeeds("bench-e2e", "e2e");
}

#[test]
fn skeleton_modes_reject_real_send_variants_before_creating_a_temporary_home() {
    for mode in ["online", "e2e"] {
        let temp = tempfile::tempdir().unwrap();
        let output = Command::new(binary())
            .args([
                "--mode",
                mode,
                "--samples",
                "1000",
                "--scenario",
                "five-tools",
            ])
            .env("TMPDIR", temp.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "{mode} fixture-only mode unexpectedly accepted send_message"
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr
                .contains("send_message is unsupported in online/e2e fixture-only skeleton modes"),
            "{mode} did not explicitly reject send_message: {stderr}"
        );
        assert!(!stderr.contains("observation-only"), "{stderr}");
        assert!(
            !stderr.contains("emo-bench-canary-in-memory-only"),
            "{stderr}"
        );
        assert!(
            std::fs::read_dir(temp.path()).unwrap().next().is_none(),
            "{mode} skeleton rejection created a temporary benchmark home"
        );
    }
}
