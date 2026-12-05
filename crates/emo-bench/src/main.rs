use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Parser;
use emo_bench::driver::{self, BenchDaemon, FIVE_TOOLS, McpClient, VariantKey};
use emo_bench::guard::{self, PerfGuard};
use emo_bench::report::{BenchReport, Metric, git_commit, machine_label};
use emo_bench::stats::quantiles;
use emo_bench::{BENCH_CANARY_TEXT, BenchArgs, BenchMode, canonical_tool};

fn variants(scenario: &str, samples: usize) -> anyhow::Result<Vec<(VariantKey, usize)>> {
    let count = samples.max(1);
    Ok(match scenario {
        "five-tools" => vec![
            (
                VariantKey {
                    tool: "desktop_status".into(),
                    path: "hot".into(),
                    limit: None,
                },
                count,
            ),
            (
                VariantKey {
                    tool: "list_channels".into(),
                    path: "hot".into(),
                    limit: None,
                },
                count,
            ),
            (
                VariantKey {
                    tool: "list_conversations".into(),
                    path: "hot".into(),
                    limit: Some(20),
                },
                count,
            ),
            (
                VariantKey {
                    tool: "read_messages".into(),
                    path: "hot".into(),
                    limit: Some(1),
                },
                count,
            ),
            (
                VariantKey {
                    tool: "read_messages".into(),
                    path: "hot".into(),
                    limit: Some(20),
                },
                count,
            ),
            (
                VariantKey {
                    tool: "send_message".into(),
                    path: "dry-run".into(),
                    limit: None,
                },
                count,
            ),
        ],
        "status" => vec![(
            VariantKey {
                tool: "desktop_status".into(),
                path: "hot".into(),
                limit: None,
            },
            count,
        )],
        "channels" => vec![(
            VariantKey {
                tool: "list_channels".into(),
                path: "hot".into(),
                limit: None,
            },
            count,
        )],
        other => bail!("unknown scenario: {other} (use five-tools, status, or channels)"),
    })
}

fn default_guard_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/performance/perf-guard.json")
}

fn load_guard(path: Option<&PathBuf>) -> anyhow::Result<PerfGuard> {
    let path = path.cloned().unwrap_or_else(default_guard_path);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("could not read guard file {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("invalid guard file {}", path.display()))
}

fn load_report(path: &PathBuf) -> anyhow::Result<BenchReport> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read report {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("invalid report {}", path.display()))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = BenchArgs::parse();
    for tool in FIVE_TOOLS {
        let _ = canonical_tool(tool);
    }
    if args.samples == 0 {
        bail!("--samples must be greater than zero");
    }
    if args.mode != BenchMode::Offline {
        println!(
            "note: {} mode is observation-only in this slice; it uses the credential-free fixture and does not touch real accounts or networks",
            match args.mode {
                BenchMode::Online => "online",
                BenchMode::E2e => "e2e",
                BenchMode::Offline => "offline",
            }
        );
    }

    let daemon = BenchDaemon::start_offline().await?;
    let mut client = McpClient::connect(&daemon).await?;
    let mut metrics = BTreeMap::new();
    for (key, samples) in variants(&args.scenario, args.samples)? {
        let timed = driver::measure(&mut client, &key, samples, 5, args.mode).await?;
        let summary = quantiles(timed.iter().map(|sample| sample.micros).collect());
        let metric = Metric {
            p50_micros: Some(summary.p50),
            p95_micros: Some(summary.p95),
            p99_micros: Some(summary.p99),
            max_micros: Some(summary.max),
            samples: summary.samples,
            body_bytes: timed.iter().map(|sample| sample.body_bytes).sum(),
        };
        metrics.insert(key.label(), metric);
    }
    daemon.shutdown().await?;

    let mut notes = vec![
        "All timings are microseconds measured through MCP tools/call over the CLI/IPC path."
            .into(),
        "Message bodies are held in memory only; reports contain no message content.".into(),
    ];
    let mut report = BenchReport {
        schema_version: 1,
        commit: git_commit(),
        date: "2026-12-05".into(),
        mode: match args.mode {
            BenchMode::Offline => "offline".into(),
            BenchMode::Online => "online".into(),
            BenchMode::E2e => "e2e".into(),
        },
        machine: machine_label(),
        samples: args.samples,
        scenario: args.scenario.clone(),
        metrics,
        canary_hits: 0,
        canary_disk_scan: "pass".into(),
        notes: std::mem::take(&mut notes),
    };

    // The canary marker is injected into the in-memory fixture only. A report
    // containing it would be a privacy failure.
    if !emo_bench::canary::report_is_clean(&report, BENCH_CANARY_TEXT)? {
        report.canary_hits = 1;
        report.canary_disk_scan = "fail".into();
    }

    if let Some(path) = &args.out {
        report.write_json(path)?;
        let findings = emo_bench::canary::scan(std::slice::from_ref(path), BENCH_CANARY_TEXT)?;
        if !findings.is_empty() {
            report.canary_hits = findings.len();
            report.canary_disk_scan = "fail".into();
            report.write_json(path)?;
            bail!(
                "canary body hit in benchmark artifact: {} (details withheld to avoid echoing the body)",
                findings[0].kind
            );
        }
    }

    let guard = load_guard(args.guard.as_ref())?;
    let mut result = guard::evaluate(&report, &guard);
    if let Some(baseline_path) = &args.baseline {
        let baseline = load_report(baseline_path)?;
        let candidate = match &args.candidate {
            Some(path) => load_report(path)?,
            None => report.clone(),
        };
        result.regressions = guard::compare(&baseline, &candidate, 0.10);
    }
    if report.canary_hits > guard.canary_disk_scan_max_hits {
        bail!(
            "canary disk scan failed: {} hit(s) in benchmark artifacts",
            report.canary_hits
        );
    }
    if !result.violations.is_empty() || !result.regressions.is_empty() {
        println!("{}", report.markdown());
        println!("guard decision: {:?}", result.decision);
        for violation in &result.violations {
            eprintln!(
                "SLO regression: {} observed {}us > limit {}us",
                violation.metric, violation.observed_p95_micros, violation.limit_micros
            );
        }
        for regression in &result.regressions {
            eprintln!("baseline regression: {regression}");
        }
        if args.fail_on_regression {
            bail!("performance guard failed");
        }
    } else {
        println!("{}", report.markdown());
        println!("guard decision: {:?}", result.decision);
    }
    Ok(())
}
