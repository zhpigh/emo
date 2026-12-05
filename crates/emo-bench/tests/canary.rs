//! Canary guardrail tests: a body written next to benchmark artifacts must be
//! caught, and clean artifacts must pass.

use std::path::PathBuf;

use emo_bench::canary;

#[test]
fn detects_a_body_written_into_the_output_directory() {
    let temp = tempfile::tempdir().unwrap();
    let body = temp.path().join("leaked.json");
    std::fs::write(
        &body,
        r#"{"message_id":"m1","text":"CANARY-SECRET-BODY-123"}"#,
    )
    .unwrap();
    let findings = canary::scan(std::slice::from_ref(&body), "CANARY-SECRET-BODY-123").unwrap();
    assert!(
        findings
            .iter()
            .any(|finding| finding.kind == "canary-body" && finding.path == body),
        "a body leaked to disk must be found"
    );
    for finding in &findings {
        let rendered = format!("{finding:?}");
        assert!(
            !rendered.contains("CANARY-SECRET-BODY-123"),
            "findings must not echo the leaked body"
        );
    }
}

#[test]
fn flags_body_shaped_keys_in_reports() {
    let temp = tempfile::tempdir().unwrap();
    let report = temp.path().join("report.json");
    std::fs::write(&report, r#"{"metrics":{},"text":"oops"}"#).unwrap();
    let findings = canary::scan(&[report], "nothing-to-find").unwrap();
    assert!(
        findings
            .iter()
            .any(|finding| finding.kind == "body-shaped-key"),
        "a body-shaped key in a report must be flagged"
    );
}

#[test]
fn clean_reports_pass_with_zero_hits() {
    let temp = tempfile::tempdir().unwrap();
    let report = temp.path().join("report.json");
    std::fs::write(
        &report,
        r#"{"metrics":{"desktop_status(hot)":{"p95_micros":397.0}},"canary_disk_scan":"pass"}"#,
    )
    .unwrap();
    let findings = canary::scan(&[report], "CANARY-SECRET-BODY-123").unwrap();
    assert!(
        findings.is_empty(),
        "clean artifacts must produce no findings"
    );
}

#[test]
fn directory_scan_only_looks_at_files() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("subdir")).unwrap();
    let findings = canary::scan_directory(temp.path(), "any").unwrap();
    assert!(findings.is_empty());
}

#[test]
fn guard_defaults_forbid_every_canary_hit() {
    let guard: emo_bench::guard::PerfGuard = serde_json::from_str("{}").unwrap();
    assert_eq!(guard.canary_disk_scan_max_hits, 0);
}

#[test]
fn real_guard_file_loads_and_keeps_the_hard_gate() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/performance/perf-guard.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let guard: emo_bench::guard::PerfGuard = serde_json::from_str(&text).unwrap();
    assert_eq!(guard.canary_disk_scan_max_hits, 0);
    assert!(guard.slo.contains_key("desktop_status(hot)"));
    assert!(guard.slo.contains_key("read_messages(1)"));
    assert!(guard.slo.contains_key("list_conversations(20)"));
    assert_eq!(guard.slo["desktop_status(hot)"].max_p95_micros, 5_000);
    assert_eq!(guard.slo["read_messages(1)"].max_p95_micros, 25_000);
    assert_eq!(guard.slo["list_conversations(20)"].max_p95_micros, 25_000);
}

#[test]
fn every_shipped_slo_key_is_actually_compared() {
    use emo_bench::guard::{PerfGuard, evaluate};
    use std::collections::BTreeMap;

    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/performance/perf-guard.json");
    let guard: PerfGuard = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut metrics = BTreeMap::new();
    for name in guard.slo.keys() {
        metrics.insert(
            name.clone(),
            emo_bench::report::Metric {
                p50_micros: Some(1.0),
                p95_micros: Some(1.0),
                p99_micros: Some(1.0),
                max_micros: Some(1.0),
                samples: 1,
                body_bytes: 0,
            },
        );
    }
    let mut report = emo_bench::report::BenchReport {
        schema_version: emo_bench::report::REPORT_SCHEMA_VERSION,
        commit: "test".into(),
        date: "2026-12-05".into(),
        mode: "offline".into(),
        machine: "test".into(),
        samples: 1,
        scenario: "five-tools".into(),
        metrics,
        canary_hits: 0,
        canary_disk_scan: "pass".into(),
        notes: Vec::new(),
    };
    assert_eq!(
        evaluate(&report, &guard).unwrap().decision,
        emo_bench::guard::GuardDecision::Pass
    );

    let missing = guard.slo.keys().next().unwrap().clone();
    report.metrics.remove(&missing);
    let error = evaluate(&report, &guard).unwrap_err();
    assert!(error.to_string().contains("missing from the report"));
}

#[tokio::test]
async fn guard_blocks_a_slow_candidate_against_the_shipped_slo() {
    use emo_bench::guard::{PerfGuard, Slo, evaluate};
    use std::collections::BTreeMap;

    let mut metrics = BTreeMap::new();
    metrics.insert(
        "desktop_status(hot)".to_string(),
        emo_bench::report::Metric {
            p50_micros: Some(10_000.0),
            p95_micros: Some(20_000.0),
            p99_micros: Some(30_000.0),
            max_micros: Some(40_000.0),
            samples: 100,
            body_bytes: 0,
        },
    );
    let report = emo_bench::report::BenchReport {
        schema_version: emo_bench::report::REPORT_SCHEMA_VERSION,
        commit: "slow".into(),
        date: "2026-12-05".into(),
        mode: "offline".into(),
        machine: "test".into(),
        samples: 100,
        scenario: "five-tools".into(),
        metrics,
        canary_hits: 0,
        canary_disk_scan: "pass".into(),
        notes: Vec::new(),
    };
    let mut guard = PerfGuard::default();
    guard.slo.insert(
        "desktop_status(hot)".to_string(),
        Slo {
            max_p95_micros: 5_000,
            note: None,
        },
    );
    let result = evaluate(&report, &guard).unwrap();
    assert_eq!(result.violations.len(), 1);
    assert_eq!(
        result.violations[0].observed_p95_micros, 20_000,
        "the slow candidate must exceed the 5 ms hot p95 limit"
    );
}
