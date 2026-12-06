use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::bail;
use clap::{Parser, error::ErrorKind};
use emo_bench::canary::{self, TextOutput};
use emo_bench::driver::{self, BenchDaemon, FIVE_TOOLS, McpClient, VariantKey};
use emo_bench::guard::{self, GuardResult, PerfGuard};
use emo_bench::report::{
    BenchReport, Metric, REPORT_SCHEMA_VERSION, git_commit, load_report, machine_label,
};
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
        _ => bail!("unknown scenario (use five-tools, status, or channels)"),
    })
}

fn utc_date_at(timestamp: std::time::SystemTime) -> String {
    let days = timestamp
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400;
    // Gregorian civil date from days since 1970-01-01 (Howard Hinnant's
    // civil-from-days algorithm), without an additional date dependency.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn report_date_utc() -> String {
    utc_date_at(std::time::SystemTime::now())
}

fn default_guard_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/performance/perf-guard.json")
}

fn load_guard(path: Option<&PathBuf>) -> anyhow::Result<PerfGuard> {
    let path = path.cloned().unwrap_or_else(default_guard_path);
    // Guard paths and JSON are untrusted input. Keep I/O and parse diagnostics
    // fixed; serde's raw errors include unknown field names and other snippets.
    let text =
        std::fs::read_to_string(&path).map_err(|_| anyhow::anyhow!("could not read guard file"))?;
    serde_json::from_str(&text).map_err(|error| {
        anyhow::anyhow!(
            "invalid guard file at line {} column {}",
            error.line(),
            error.column()
        )
    })
}

fn scan_file(path: &Path) -> anyhow::Result<Vec<canary::CanaryFinding>> {
    Ok(canary::scan_with_canaries(
        &[path.to_path_buf()],
        &[BENCH_CANARY_TEXT.to_owned()],
    )?)
}

fn parse_args() -> anyhow::Result<BenchArgs> {
    match BenchArgs::try_parse() {
        Ok(args) => Ok(args),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            error.exit()
        }
        // Clap's default error renders the invalid raw value. Command-line
        // values are untrusted, so emit only a fixed category.
        Err(_) => bail!("invalid command line; use --help for usage"),
    }
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        // Never echo the fixture body in any recognized encoding, even if an
        // untrusted path or diagnostic contains it.
        let message = canary::redact_sensitive(&format!("{error:#}"), BENCH_CANARY_TEXT);
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}

async fn run() -> anyhow::Result<()> {
    let args = parse_args()?;
    for tool in FIVE_TOOLS {
        let _ = canonical_tool(tool);
    }
    if args.samples == 0 {
        bail!("--samples must be greater than zero");
    }
    if args.candidate.is_some() && args.baseline.is_none() {
        bail!("--candidate requires --baseline");
    }
    let benchmark_variants = variants(&args.scenario, args.samples)?;
    if args.mode != BenchMode::Offline
        && benchmark_variants
            .iter()
            .any(|(key, _)| key.tool == "send_message")
    {
        bail!(
            "send_message is unsupported in online/e2e fixture-only skeleton modes; use --scenario status or --mode offline"
        );
    }
    if args.mode != BenchMode::Offline {
        println!(
            "note: {} mode is a fixture-only skeleton; it uses the credential-free fixture, does not touch real accounts or networks, and does not support live send/e2e observation",
            match args.mode {
                BenchMode::Online => "online",
                BenchMode::E2e => "e2e",
                BenchMode::Offline => "offline",
            }
        );
    }

    // The shipped guard covers the full five-tools metric set. Partial scenarios
    // skip that default guard rather than inventing or silently dropping metrics;
    // an explicit guard still applies and fails closed on missing keys.
    let guard_requested = args.guard.is_some();
    let use_guard = guard_requested || args.scenario == "five-tools";
    let guard = if use_guard {
        Some(load_guard(args.guard.as_ref())?)
    } else {
        None
    };
    let mut findings = Vec::new();
    if use_guard {
        let guard_path = args.guard.clone().unwrap_or_else(default_guard_path);
        findings.extend(scan_file(&guard_path)?);
    }
    if let Some(path) = &args.baseline {
        findings.extend(scan_file(path)?);
    }
    if let Some(path) = &args.candidate {
        findings.extend(scan_file(path)?);
    }
    if !findings.is_empty() {
        bail!(
            "canary body hit in benchmark input artifact: {} (details withheld to avoid echoing the body)",
            findings[0].kind
        );
    }
    let baseline_report = args
        .baseline
        .as_ref()
        .map(|path| load_report(path))
        .transpose()?;
    let candidate_report = args
        .candidate
        .as_ref()
        .map(|path| load_report(path))
        .transpose()?;

    let daemon = BenchDaemon::start_offline().await?;
    let mut client = McpClient::connect(&daemon).await?;
    let mut metrics = BTreeMap::new();
    for (key, samples) in benchmark_variants {
        let timed = driver::measure(&mut client, &key, samples, 5, args.mode).await?;
        let summary = quantiles(timed.iter().map(|sample| sample.full_path_micros).collect());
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
    let server_shutdown = client.shutdown().await;
    let artifact_findings = daemon.shutdown().await?;
    findings.extend(artifact_findings);
    let server_log = server_shutdown?;
    let server_failed = server_log.is_some();

    let mut notes = vec![
        "All timings are full-path microseconds: MCP request construction/encoding, transport, response decoding, JSON parsing, and tool-result extraction.".into(),
        "Message bodies, including send request bodies, are held in memory only; reports contain no message content.".into(),
    ];
    let mut report = BenchReport {
        schema_version: REPORT_SCHEMA_VERSION,
        commit: git_commit(),
        date: report_date_utc(),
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

    if !emo_bench::canary::report_is_clean(&report, BENCH_CANARY_TEXT)? {
        findings.push(canary::CanaryFinding {
            path: PathBuf::from("<serialized-report>"),
            kind: "body-shaped-key".into(),
        });
    }
    if let Some(log) = server_log {
        findings.extend(canary::scan_bytes(
            Path::new("<mcp-server-log>"),
            log.as_bytes(),
            &[BENCH_CANARY_TEXT.to_owned()],
            true,
        ));
    }

    // A server error is a failed benchmark even when its diagnostic is clean.
    // Canary findings take precedence so a leaked body is never hidden by the
    // generic server-exit error.
    if findings.is_empty() && server_failed {
        bail!("MCP server exited with an error");
    }
    if !findings.is_empty() {
        report.canary_hits = findings.len();
        report.canary_disk_scan = "fail".into();
        if let Some(path) = &args.out {
            report.write_json(path)?;
        }
        bail!(
            "canary body hit in benchmark artifact: {} (details withheld to avoid echoing the body)",
            findings[0].kind
        );
    }

    // An explicit candidate is the report being gated and rendered. The fresh
    // benchmark still proves the local MCP path is healthy and canary-clean,
    // but it must not mask a candidate that violates an explicit SLO.
    let mut effective_report = candidate_report.clone().unwrap_or_else(|| report.clone());
    if let Some(path) = &args.out {
        effective_report.write_json(path)?;
        findings.extend(scan_file(path)?);
        if !findings.is_empty() {
            effective_report.canary_hits = findings.len();
            effective_report.canary_disk_scan = "fail".into();
            effective_report.write_json(path)?;
            bail!(
                "canary body hit in benchmark artifact: {} (details withheld to avoid echoing the body)",
                findings[0].kind
            );
        }
    }

    let comparison_requested = baseline_report.is_some();
    let guard_evaluated = guard.is_some();
    let mut result = if let Some(guard) = &guard {
        guard::evaluate(&effective_report, guard)?
    } else {
        GuardResult {
            decision: guard::GuardDecision::Pass,
            violations: Vec::new(),
            regressions: Vec::new(),
        }
    };
    if let Some(baseline) = baseline_report {
        let candidate = candidate_report.unwrap_or_else(|| report.clone());
        result.regressions = guard::compare(&baseline, &candidate, 0.10)?;
        if !result.regressions.is_empty() {
            result.decision = guard::GuardDecision::Fail;
        }
    }
    let decision_line = if guard_evaluated || comparison_requested {
        format!("guard decision: {:?}", result.decision)
    } else {
        "guard decision: skipped (partial scenario; no explicit guard)".into()
    };

    let mut output = TextOutput::default();
    if !result.violations.is_empty() || !result.regressions.is_empty() {
        output.push_stdout(&effective_report.markdown());
        output.push_stdout(&decision_line);
        for violation in &result.violations {
            output.push_stderr(&format!(
                "SLO regression: metric at index {} observed {}us > limit {}us",
                violation.metric_index, violation.observed_p95_micros, violation.limit_micros
            ));
        }
        for regression in &result.regressions {
            output.push_stderr(&format!("baseline regression: {regression}"));
        }
    } else {
        output.push_stdout(&effective_report.markdown());
        output.push_stdout(&decision_line);
    }

    let output_findings = output.findings(BENCH_CANARY_TEXT);
    if !output_findings.is_empty() {
        bail!(
            "canary body hit in benchmark output: {} (details withheld to avoid echoing the body)",
            output_findings[0].kind
        );
    }
    output.emit();

    // Explicit guard and baseline/candidate modes are gates by default. Partial
    // scenarios skip the default full guard; an explicit guard still fails closed.
    // The compatibility flag only makes an evaluated SLO-only run blocking.
    if (guard_requested || comparison_requested || args.fail_on_regression)
        && (!result.violations.is_empty() || !result.regressions.is_empty())
    {
        bail!("performance guard failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_date_uses_utc_calendar_boundaries() {
        for (seconds, expected) in [
            (0, "1970-01-01"),
            (86_399, "1970-01-01"),
            (86_400, "1970-01-02"),
            (951_782_400, "2000-02-29"),
            (1_709_164_800, "2024-02-29"),
            (1_709_251_199, "2024-02-29"),
            (1_709_251_200, "2024-03-01"),
        ] {
            let timestamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            assert_eq!(utc_date_at(timestamp), expected);
        }
        assert!(
            report_date_utc()
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-')
        );
    }
}
