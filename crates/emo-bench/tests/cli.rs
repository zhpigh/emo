//! CLI fail-closed tests. These exercise the real binary so a bad guard,
//! baseline, candidate, or canary artifact cannot accidentally exit zero.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use emo_bench::BENCH_CANARY_TEXT;
use emo_bench::canary;
use serde_json::{Value, json};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_emo-bench")
}

fn run(args: &[String], stdout_path: &Path, stderr_path: &Path) -> Output {
    let stdout = File::create(stdout_path).unwrap();
    let stderr = File::create(stderr_path).unwrap();
    Command::new(binary())
        .args(args)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .output()
        .unwrap()
}

fn read(path: &Path) -> String {
    let mut text = String::new();
    File::open(path).unwrap().read_to_string(&mut text).unwrap();
    text
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn write_guard(path: &Path, value: Value) {
    std::fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn valid_status_report() -> Value {
    json!({
        "schema_version": 2,
        "commit": "baseline",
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
    })
}

#[test]
fn cli_output_files_and_report_are_canary_clean() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let report = temp.path().join("report.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));

    let output = run(
        &strings(&[
            "--mode",
            "offline",
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
            "--out",
            report.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(
        output.status.success(),
        "offline status benchmark failed: {}",
        read(&stderr)
    );
    for path in [&report, &stdout, &stderr] {
        let findings = canary::scan(std::slice::from_ref(path), BENCH_CANARY_TEXT).unwrap();
        assert!(findings.is_empty(), "unclean artifact: {}", path.display());
    }
    let report: Value = serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert_eq!(report["mode"], "offline");
    assert!(report["metrics"]["desktop_status(hot)"]["p95_micros"].is_number());
    assert!(read(&stdout).contains("full-path"));
}

#[test]
fn cli_skeleton_send_rejection_precedes_benchmark_setup() {
    for mode in ["online", "e2e"] {
        let temp = tempfile::tempdir().unwrap();
        let temporary_root = temp.path().join("temporary-root");
        std::fs::create_dir(&temporary_root).unwrap();
        let stdout = temp.path().join("stdout.txt");
        let stderr = temp.path().join("stderr.txt");
        let guard = temp.path().join("guard.json");
        std::fs::write(&guard, b"{not-json").unwrap();
        let stdout_file = File::create(&stdout).unwrap();
        let stderr_file = File::create(&stderr).unwrap();
        let output = Command::new(binary())
            .args([
                "--mode",
                mode,
                "--samples",
                "1000",
                "--scenario",
                "five-tools",
                "--guard",
            ])
            .arg(&guard)
            .env("TMPDIR", &temporary_root)
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .output()
            .unwrap();

        assert!(
            !output.status.success(),
            "{mode} skeleton mode unexpectedly accepted send_message"
        );
        let stderr_text = read(&stderr);
        assert!(
            stderr_text
                .contains("send_message is unsupported in online/e2e fixture-only skeleton modes"),
            "{mode} did not provide an actionable rejection: {stderr_text}"
        );
        assert!(!stderr_text.contains(BENCH_CANARY_TEXT), "{stderr_text}");
        assert!(read(&stdout).is_empty(), "rejection wrote benchmark output");
        assert!(
            std::fs::read_dir(&temporary_root).unwrap().next().is_none(),
            "{mode} skeleton rejection left a temporary benchmark home"
        );
    }
}

#[test]
fn cli_rejects_missing_malformed_and_mismatched_baselines() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));
    let base_args = strings(&[
        "--samples",
        "1",
        "--scenario",
        "status",
        "--guard",
        guard.to_str().unwrap(),
    ]);

    let missing = temp.path().join("missing.json");
    let mut args = base_args.clone();
    args.extend(strings(&["--baseline", missing.to_str().unwrap()]));
    let output = run(&args, &stdout, &stderr);
    assert!(!output.status.success());
    assert!(read(&stderr).contains("could not read report"));

    let malformed = temp.path().join("malformed.json");
    std::fs::write(&malformed, b"{not-json").unwrap();
    let mut args = base_args.clone();
    args.extend(strings(&["--baseline", malformed.to_str().unwrap()]));
    let output = run(&args, &stdout, &stderr);
    assert!(!output.status.success());
    assert!(read(&stderr).contains("invalid report"));

    let mismatched = temp.path().join("mismatched.json");
    let mut value = valid_status_report();
    value["metrics"] = json!({});
    std::fs::write(&mismatched, serde_json::to_vec(&value).unwrap()).unwrap();
    let mut args = base_args.clone();
    args.extend(strings(&["--baseline", mismatched.to_str().unwrap()]));
    let output = run(&args, &stdout, &stderr);
    assert!(!output.status.success());
    assert!(read(&stderr).contains("must not be empty"));
}

#[test]
fn cli_rejects_missing_and_malformed_candidates() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let baseline = temp.path().join("baseline.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));
    std::fs::write(
        &baseline,
        serde_json::to_vec(&valid_status_report()).unwrap(),
    )
    .unwrap();
    let base_args = strings(&[
        "--samples",
        "1",
        "--scenario",
        "status",
        "--guard",
        guard.to_str().unwrap(),
        "--baseline",
        baseline.to_str().unwrap(),
    ]);

    let missing = temp.path().join("missing-candidate.json");
    let mut args = base_args.clone();
    args.extend(strings(&["--candidate", missing.to_str().unwrap()]));
    let output = run(&args, &stdout, &stderr);
    assert!(!output.status.success());
    assert!(read(&stderr).contains("could not read report"));

    let malformed = temp.path().join("malformed-candidate.json");
    std::fs::write(&malformed, b"{not-json").unwrap();
    let mut args = base_args;
    args.extend(strings(&["--candidate", malformed.to_str().unwrap()]));
    let output = run(&args, &stdout, &stderr);
    assert!(!output.status.success());
    assert!(read(&stderr).contains("invalid report"));
}

#[test]
fn cli_rejects_candidate_without_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let candidate = temp.path().join("candidate.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));
    std::fs::write(
        &candidate,
        serde_json::to_vec(&valid_status_report()).unwrap(),
    )
    .unwrap();
    let output = run(
        &strings(&[
            "--guard",
            guard.to_str().unwrap(),
            "--candidate",
            candidate.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    assert!(read(&stderr).contains("--candidate requires --baseline"));
}

#[test]
fn cli_canary_hit_in_benchmark_json_exits_nonzero_without_echoing_body() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let baseline = temp.path().join("baseline.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));
    let mut value = valid_status_report();
    value["notes"] = json!([BENCH_CANARY_TEXT]);
    std::fs::write(&baseline, serde_json::to_vec(&value).unwrap()).unwrap();

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(stderr.contains("canary body hit"));
    assert!(
        !stderr.contains(BENCH_CANARY_TEXT),
        "error must redact the body"
    );
}

#[test]
fn cli_explicit_guard_blocks_slo_without_compatibility_flag() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(
        &guard,
        json!({
            "slo": {
                "desktop_status(hot)": { "max_p95_micros": 0 }
            },
            "canary_disk_scan_max_hits": 0
        }),
    );

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    assert!(read(&stderr).contains("SLO regression: metric at index 0"));
}

#[test]
fn cli_explicit_candidate_is_checked_against_slo_and_rendered() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let baseline = temp.path().join("baseline.json");
    let candidate = temp.path().join("candidate.json");
    let output_report = temp.path().join("report.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(
        &guard,
        json!({
            "slo": {
                "desktop_status(hot)": { "max_p95_micros": 5000 }
            }
        }),
    );

    let mut baseline_report = valid_status_report();
    baseline_report["commit"] = json!("baseline");
    baseline_report["metrics"]["desktop_status(hot)"]["p95_micros"] = json!(9_000.0);
    let mut candidate_report = valid_status_report();
    candidate_report["commit"] = json!("candidate");
    candidate_report["metrics"]["desktop_status(hot)"]["p95_micros"] = json!(9_500.0);
    std::fs::write(&baseline, serde_json::to_vec(&baseline_report).unwrap()).unwrap();
    std::fs::write(&candidate, serde_json::to_vec(&candidate_report).unwrap()).unwrap();

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--candidate",
            candidate.to_str().unwrap(),
            "--out",
            output_report.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(stderr.contains("SLO regression: metric at index 0 observed 9500us > limit 5000us"));
    assert!(!stderr.contains("baseline regression"));
    let stdout = read(&stdout);
    assert!(stdout.contains("- commit: `candidate`"));
    assert!(stdout.contains("guard decision: Fail"));
    let rendered: Value = serde_json::from_slice(&std::fs::read(&output_report).unwrap()).unwrap();
    assert_eq!(rendered["commit"], "candidate");
    assert_eq!(
        rendered["metrics"]["desktop_status(hot)"]["p95_micros"],
        9_500.0
    );
}

#[test]
fn cli_guard_rejects_unknown_top_level_and_slo_fields() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    let base_args = strings(&[
        "--samples",
        "1",
        "--scenario",
        "status",
        "--guard",
        guard.to_str().unwrap(),
    ]);

    write_guard(
        &guard,
        json!({
            "slos": {
                "desktop_status(hot)": { "max_p95_micros": 0 }
            }
        }),
    );
    let output = run(&base_args, &stdout, &stderr);
    assert!(!output.status.success());
    let diagnostic = read(&stderr);
    assert!(diagnostic.contains("invalid guard file at line"));
    assert!(!diagnostic.contains("slos"));

    write_guard(
        &guard,
        json!({
            "slo": {
                "desktop_status(hot)": {
                    "max_p95_micros": 5000,
                    "max_p95_micro": 5000
                }
            }
        }),
    );
    let output = run(&base_args, &stdout, &stderr);
    assert!(!output.status.success());
    let diagnostic = read(&stderr);
    assert!(diagnostic.contains("invalid guard file at line"));
    assert!(!diagnostic.contains("max_p95_micro"));
}

#[test]
fn cli_guard_parse_errors_do_not_echo_untrusted_fields_or_paths() {
    let temp = tempfile::tempdir().unwrap();
    let marker = "ATTACKER-CONTROLLED-UNKNOWN-KEY";
    let guard = temp
        .path()
        .join(format!("guard-{marker}\n{}.json", BENCH_CANARY_TEXT));
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    let mut object = serde_json::Map::new();
    object.insert(
        format!("{marker}\n{BENCH_CANARY_TEXT}"),
        serde_json::json!({}),
    );
    std::fs::write(&guard, serde_json::to_vec(&Value::Object(object)).unwrap()).unwrap();

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(stderr.contains("invalid guard file at line"));
    assert_eq!(stderr.lines().count(), 1);
    assert!(!stderr.contains(marker));
    assert!(!stderr.contains(BENCH_CANARY_TEXT));
    assert!(!stderr.contains(guard.to_str().unwrap()));
}

#[test]
fn cli_guard_read_errors_do_not_echo_untrusted_paths() {
    let temp = tempfile::tempdir().unwrap();
    let marker = "ATTACKER-CONTROLLED-GUARD-PATH";
    let guard = temp
        .path()
        .join(format!("missing-{marker}\n{}.json", BENCH_CANARY_TEXT));
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(stderr.contains("could not read guard file"));
    assert_eq!(stderr.lines().count(), 1);
    assert!(!stderr.contains(marker));
    assert!(!stderr.contains(BENCH_CANARY_TEXT));
    assert!(!stderr.contains(guard.to_str().unwrap()));
}

#[test]
fn cli_unknown_and_missing_slo_keys_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(
        &guard,
        json!({
            "slo": {
                "typo(hot)": { "max_p95_micros": 5000 }
            }
        }),
    );
    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    assert!(read(&stderr).contains("missing from the report"));

    let shipped_guard =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/performance/perf-guard.json");
    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            shipped_guard.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    assert!(read(&stderr).contains("missing from the report"));
}

#[test]
fn cli_slow_candidate_fails_by_default() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let baseline = temp.path().join("baseline.json");
    let candidate = temp.path().join("candidate.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));

    let mut baseline_report = valid_status_report();
    let mut candidate_report = valid_status_report();
    let secret_key = "private-message-body";
    let baseline_metric = baseline_report["metrics"]
        .as_object_mut()
        .unwrap()
        .remove("desktop_status(hot)")
        .unwrap();
    candidate_report["metrics"]
        .as_object_mut()
        .unwrap()
        .remove("desktop_status(hot)")
        .unwrap();
    let mut candidate_metric = baseline_metric.clone();
    candidate_metric["p95_micros"] = json!(1_000_000.0);
    baseline_report["metrics"][secret_key] = baseline_metric;
    candidate_report["metrics"][secret_key] = candidate_metric;
    std::fs::write(&baseline, serde_json::to_vec(&baseline_report).unwrap()).unwrap();
    std::fs::write(&candidate, serde_json::to_vec(&candidate_report).unwrap()).unwrap();

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--candidate",
            candidate.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(
        stderr.contains("baseline regression: metric at index 0"),
        "the explicit slow candidate must fail the regression gate by default; stderr: {stderr}"
    );
    assert!(!stderr.contains(secret_key));
}

#[test]
fn cli_parse_errors_do_not_echo_canary_values() {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

    let temp = tempfile::tempdir().unwrap();
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    let output = run(
        &strings(&["--samples", BENCH_CANARY_TEXT]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(stderr.contains("invalid command line"));
    assert!(!stderr.contains(BENCH_CANARY_TEXT));
    assert!(!stderr.contains(&BASE64.encode(BENCH_CANARY_TEXT.as_bytes())));
}

#[test]
fn cli_base64_canary_in_guard_note_exits_nonzero_without_echoing_it() {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    let encoded = BASE64.encode(BENCH_CANARY_TEXT.as_bytes());
    write_guard(
        &guard,
        json!({
            "slo": {
                "desktop_status(hot)": {
                    "max_p95_micros": 5000,
                    "note": encoded
                }
            }
        }),
    );
    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(stderr.contains("canary body hit"));
    assert!(!stderr.contains(BENCH_CANARY_TEXT));
    assert!(!stderr.contains(&encoded));
}

#[test]
fn cli_rejects_schema_one_baseline_without_silent_migration() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let baseline = temp.path().join("baseline.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));
    let mut value = valid_status_report();
    value["schema_version"] = json!(1);
    std::fs::write(&baseline, serde_json::to_vec(&value).unwrap()).unwrap();

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(stderr.contains("unsupported report schema version 1"));
    assert!(stderr.contains("regenerated full-path baseline"));
}

#[test]
fn cli_guard_errors_do_not_echo_untrusted_metric_keys() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    let secret_key = "private-message-body";
    write_guard(
        &guard,
        json!({
            "slo": {
                (secret_key): { "max_p95_micros": 5000 }
            }
        }),
    );
    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    let stderr = read(&stderr);
    assert!(stderr.contains("SLO metric at index 0 is missing from the report"));
    assert!(!stderr.contains(secret_key));
}

#[test]
fn cli_rejects_candidate_with_non_passing_canary_state() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let baseline = temp.path().join("baseline.json");
    let candidate = temp.path().join("candidate.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));
    std::fs::write(
        &baseline,
        serde_json::to_vec(&valid_status_report()).unwrap(),
    )
    .unwrap();
    let mut candidate_report = valid_status_report();
    candidate_report["canary_disk_scan"] = json!("fail");
    std::fs::write(&candidate, serde_json::to_vec(&candidate_report).unwrap()).unwrap();

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--candidate",
            candidate.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    assert!(read(&stderr).contains("canary disk scan did not pass"));
}

#[test]
fn cli_rejects_empty_candidate_metric_map() {
    let temp = tempfile::tempdir().unwrap();
    let guard = temp.path().join("guard.json");
    let baseline = temp.path().join("baseline.json");
    let candidate = temp.path().join("candidate.json");
    let stdout = temp.path().join("stdout.txt");
    let stderr = temp.path().join("stderr.txt");
    write_guard(&guard, json!({}));
    std::fs::write(
        &baseline,
        serde_json::to_vec(&valid_status_report()).unwrap(),
    )
    .unwrap();
    let mut candidate_report = valid_status_report();
    candidate_report["metrics"] = json!({});
    std::fs::write(&candidate, serde_json::to_vec(&candidate_report).unwrap()).unwrap();

    let output = run(
        &strings(&[
            "--samples",
            "1",
            "--scenario",
            "status",
            "--guard",
            guard.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--candidate",
            candidate.to_str().unwrap(),
        ]),
        &stdout,
        &stderr,
    );
    assert!(!output.status.success());
    assert!(read(&stderr).contains("metric map must not be empty"));
}
