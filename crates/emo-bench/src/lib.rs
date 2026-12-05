//! Benchmark harness for emo’s five unified tools.
//!
//! The offline driver starts an isolated daemon and exercises the real MCP
//! `tools/call` surface over in-memory stdio. It never bypasses a tool to call
//! daemon internals, and its JSON output contains timings and metadata only.

pub mod canary;
pub mod driver;
pub mod guard;
pub mod report;
pub mod stats;

use std::path::PathBuf;

use clap::Parser;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BenchMode {
    Offline,
    Online,
    E2e,
}

#[derive(Debug, Clone, Parser)]
#[command(name = "emo-bench", version, about = "Benchmark the unified emo tools")]
pub struct BenchArgs {
    /// Benchmark mode. Offline is credential-free; benchmark guards are
    /// operator-run and not currently enforced by CI.
    #[arg(long, default_value = "offline")]
    pub mode: BenchMode,
    /// Samples per measured variant (one tool/path/limit combination).
    #[arg(long, default_value_t = 1000)]
    pub samples: usize,
    /// Write the timing report as JSON.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,
    /// Guard thresholds JSON. The default docs/performance/perf-guard.json is
    /// evaluated for five-tools; partial scenarios skip it unless explicitly set.
    #[arg(long, value_name = "PATH")]
    pub guard: Option<PathBuf>,
    /// Baseline report for A/B comparison.
    #[arg(long, value_name = "PATH")]
    pub baseline: Option<PathBuf>,
    /// Candidate report for A/B comparison (defaults to this run).
    #[arg(long, value_name = "PATH")]
    pub candidate: Option<PathBuf>,
    /// Only run one scenario: five-tools, status, or channels. Partial scenarios
    /// skip the default full guard unless --guard is explicit. Online/e2e
    /// fixture-only modes reject send_message in five-tools.
    #[arg(long, default_value = "five-tools")]
    pub scenario: String,
    /// Compatibility flag: exit non-zero on SLO failures. A/B baseline
    /// regressions always fail closed, with or without this flag.
    #[arg(long)]
    pub fail_on_regression: bool,
}

pub const BENCH_CANARY_PREFIX: &str = "EMO_BENCH_CANARY_";
pub const BENCH_CANARY_TEXT: &str = "emo-bench-canary-in-memory-only";

pub fn canonical_tool(name: &str) -> &str {
    match name {
        "status" | "desktop_status" => "desktop_status",
        "channels" | "list_channels" => "list_channels",
        "conversations" | "list_conversations" => "list_conversations",
        "messages" | "read_messages" => "read_messages",
        "send" | "send_message" => "send_message",
        other => other,
    }
}
