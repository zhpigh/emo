//! Core MCP `tools/call` driver.
//!
//! All modes use the same wire path as a real Harness: newline-delimited
//! JSON-RPC into `emo-mcp::serve` over an in-memory duplex stream. Timing
//! starts immediately before the request line and ends after the
//! newline-terminated response is parsed, so it includes MCP serialization and
//! IPC, but excludes model reasoning. Online and e2e modes are skeleton-only in
//! this slice: they use the same credential-free fixture and are marked as
//! observation-only; they never touch real accounts or networks.

use std::io;
use std::sync::Arc;
use std::time::Instant;
use tokio::task::JoinHandle;

use emo_core::{EmoResult, SecretBytes, now_unix_ms};
use emo_mcp::serve;
use emo_testkit::{FakeChannel, FakeDesktopChannel, FakeInjector};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::duplex;

use crate::{BENCH_CANARY_PREFIX, BENCH_CANARY_TEXT, BenchMode};

pub const FIVE_TOOLS: [&str; 5] = [
    "list_channels",
    "list_conversations",
    "read_messages",
    "send_message",
    "desktop_status",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariantKey {
    pub tool: String,
    pub path: String,
    pub limit: Option<usize>,
}

impl VariantKey {
    pub fn label(&self) -> String {
        match self.limit {
            Some(limit) => format!("{}({limit})", self.tool),
            None => format!("{}({})", self.tool, self.path),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimedSample {
    pub micros: u128,
    pub body_bytes: usize,
}

pub struct BenchDaemon {
    _injector: FakeInjector,
    handle: emo_daemon::DaemonHandle,
    home: std::path::PathBuf,
}

impl BenchDaemon {
    /// Start a private daemon with one in-memory channel. The benchmark owns a
    /// unique EMO_HOME so it never touches a user's running daemon or account.
    pub async fn start_offline() -> EmoResult<Self> {
        // Unix sockets are length-limited, so keep the home name short and
        // unique within a process.
        static RUN_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = RUN_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "emo-bench-{}-{}-{}",
            std::process::id(),
            now_unix_ms(),
            unique
        ));
        let paths = emo_daemon::EmoPaths::from_home(&root);
        // The desktop benchmark charges the daemon's shared send rate budget,
        // so the offline run uses a policy wide enough for thousands of calls
        // while production policy semantics stay unchanged.
        let policy = emo_core::Policy {
            rate: emo_core::RateBudget {
                per_minute: u32::MAX / 2,
                per_hour: u32::MAX / 2,
            },
            ..emo_core::Policy::default()
        };
        let (channel, injector) = FakeChannel::new();
        let channel = Arc::new(channel);
        let desktop = Arc::new(FakeDesktopChannel::new());
        let handle = emo_daemon::start(
            paths.clone(),
            emo_daemon::ServerConfig {
                ring: emo_daemon::RingConfig::default(),
                policy,
            },
            vec![
                channel.clone() as Arc<dyn emo_core::Channel>,
                desktop as Arc<dyn emo_core::Channel>,
            ],
        )
        .await?;
        let client = emo_daemon::IpcClient::new(&paths);
        let conversation = "bench-conversation";
        for index in 0..120 {
            let text = if index == 0 {
                BENCH_CANARY_TEXT.to_owned()
            } else {
                format!("fixture-{index}")
            };
            injector.inject_text(conversation, &format!("bench-message-{index}"), &text)?;
        }
        // Wait until the first event has reached the daemon ring.
        for _ in 0..100 {
            let response = client
                .request(emo_daemon::Command::ReadMessages {
                    conversation_id: Some(conversation.into()),
                    after: None,
                    limit: Some(1),
                })
                .await?;
            if let emo_daemon::ResponseBody::Messages { messages } = response
                && !messages.is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok(Self {
            _injector: injector,
            handle,
            home: root,
        })
    }

    pub fn paths(&self) -> emo_daemon::EmoPaths {
        let run = self.handle.token_path.parent().unwrap();
        emo_daemon::EmoPaths::from_home(run.parent().unwrap())
    }

    pub async fn shutdown(self) -> io::Result<()> {
        self.handle.shutdown().await?;
        // Remove the per-run home; the daemon's own Drop already removed the
        // socket and capability token. Task facts there are metadata-only, but
        // a benchmark run leaves nothing behind.
        let _ = std::fs::remove_dir_all(&self.home);
        Ok(())
    }
}

/// One long-lived MCP client session, equivalent to a warm Harness connection.
pub struct McpClient {
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    reader: tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    id: u64,
    _server: JoinHandle<()>,
}

impl McpClient {
    pub async fn connect(daemon: &BenchDaemon) -> io::Result<Self> {
        let paths = daemon.paths();
        let client = emo_daemon::IpcClient::new(&paths);
        let (harness_side, server_side) = duplex(1 << 20);
        let (server_reader, server_writer) = tokio::io::split(server_side);
        let (client_reader, client_writer) = tokio::io::split(harness_side);
        let server = tokio::spawn(async move {
            if let Err(error) = serve(server_reader, server_writer, client).await {
                eprintln!("emo-bench mcp server ended: {error}");
            }
        });
        Ok(Self {
            writer: client_writer,
            reader: tokio::io::BufReader::new(client_reader),
            id: 0,
            _server: server,
        })
    }

    pub async fn call(&mut self, tool: &str, arguments: Value) -> anyhow::Result<(String, u128)> {
        self.id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": self.id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        let mut line = serde_json::to_string(&request)?;
        line.push('\n');
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let start = Instant::now();
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        let mut response = String::new();
        self.reader.read_line(&mut response).await?;
        let elapsed = start.elapsed().as_micros();
        if response.is_empty() {
            anyhow::bail!("MCP server closed the connection");
        }
        let value: Value = serde_json::from_str(response.trim_end())?;
        if value.get("error").is_some() {
            anyhow::bail!("MCP error: {}", value["error"]);
        }
        let text = value["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        if value["result"]["isError"].as_bool().unwrap_or(false) {
            anyhow::bail!("tool error: {text}");
        }
        Ok((text, elapsed))
    }
}

/// Drive a single variant through the MCP tools/call surface.
pub async fn measure(
    client: &mut McpClient,
    key: &VariantKey,
    samples: usize,
    warmup: usize,
    mode: BenchMode,
) -> anyhow::Result<Vec<TimedSample>> {
    let mut results = Vec::with_capacity(samples.min(10_000));
    for index in 0..warmup + samples {
        let arguments = match key.tool.as_str() {
            "list_channels" => json!({}),
            "list_conversations" => json!({}),
            "read_messages" => json!({
                "conversation_id": "bench-conversation",
                "limit": key.limit.unwrap_or(1)
            }),
            "send_message" => {
                if mode != BenchMode::Offline {
                    anyhow::bail!(
                        "real send is observation-only in this slice; use --mode offline"
                    );
                }
                json!({
                    "channel": "fake",
                    "conversation_id": "bench-conversation",
                    "text": format!("{BENCH_CANARY_PREFIX}{}", now_unix_ms())
                })
            }
            "desktop_status" => json!({ "connector": "wechat" }),
            other => anyhow::bail!("unknown benchmark tool: {other}"),
        };
        let (text, micros) = client.call(&key.tool, arguments).await?;
        if index >= warmup {
            results.push(TimedSample {
                micros,
                body_bytes: text.len(),
            });
        }
    }
    Ok(results)
}

/// Body used for dry-run-only accounting; it is never logged or persisted.
pub fn dry_run_body(text: &str) -> SecretBytes {
    SecretBytes::from_text(text)
}
