//! Core MCP `tools/call` driver.
//!
//! All modes use the same wire path as a real Harness: newline-delimited
//! JSON-RPC into `emo-mcp::serve` over an in-memory duplex stream. Timing
//! starts before request construction/encoding and ends after response decoding,
//! JSON parsing, and tool-result extraction, so it includes the complete MCP
//! request/response path but excludes model reasoning. Online and e2e modes are
//! fixture-only skeletons in this slice: they use the same credential-free
//! fixture, never touch real accounts or networks, and do not support live
//! send/e2e observation.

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

use crate::{BENCH_CANARY_TEXT, BenchMode};

const MCP_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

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
    /// Complete MCP request encoding through response parsing, in microseconds.
    pub full_path_micros: u128,
    pub body_bytes: usize,
}

pub struct BenchDaemon {
    _injector: FakeInjector,
    handle: emo_daemon::DaemonHandle,
    home: TemporaryHome,
}

struct TemporaryHome(std::path::PathBuf);

impl Drop for TemporaryHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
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
        let home = TemporaryHome(root);
        let paths = emo_daemon::EmoPaths::from_home(&home.0);
        // The desktop and send benchmarks charge the daemon's shared send rate
        // budget, so the offline run explicitly enables its isolated fake
        // channel and uses a budget wide enough for thousands of calls. The
        // production default remains send-disabled.
        let policy = emo_core::Policy {
            allow_send: true,
            allowed_channels: vec!["fake".into()],
            allowed_conversations: vec!["bench-conversation".into()],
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
                ..emo_daemon::ServerConfig::default()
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
            if let emo_daemon::ResponseBody::Messages { messages, .. } = response
                && !messages.is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok(Self {
            _injector: injector,
            handle,
            home,
        })
    }

    pub fn paths(&self) -> emo_daemon::EmoPaths {
        let run = self.handle.token_path.parent().unwrap();
        emo_daemon::EmoPaths::from_home(run.parent().unwrap())
    }

    /// Root of the isolated per-run artifact directory.
    pub fn artifact_root(&self) -> &std::path::Path {
        &self.home.0
    }

    pub async fn shutdown(self) -> io::Result<Vec<crate::canary::CanaryFinding>> {
        self.handle.shutdown().await?;
        // The daemon owns the only expected special file (its Unix socket).
        // Stop it before scanning so a leftover socket is a real failure rather
        // than a routine artifact, then remove the per-run home even when the
        // scan reports an error.
        crate::canary::scan_directory_recursive(&self.home.0, BENCH_CANARY_TEXT)
    }
}

/// One long-lived MCP client session, equivalent to a warm Harness connection.
pub struct McpClient {
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    reader: tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    id: u64,
    _server: JoinHandle<anyhow::Result<()>>,
}

impl McpClient {
    pub async fn connect(daemon: &BenchDaemon) -> io::Result<Self> {
        let paths = daemon.paths();
        let client = emo_daemon::IpcClient::new(&paths);
        let (harness_side, server_side) = duplex(1 << 20);
        let (server_reader, server_writer) = tokio::io::split(server_side);
        let (client_reader, client_writer) = tokio::io::split(harness_side);
        let server = tokio::spawn(serve(server_reader, server_writer, client));
        Ok(Self {
            writer: client_writer,
            reader: tokio::io::BufReader::new(client_reader),
            id: 0,
            _server: server,
        })
    }

    /// Close the in-memory transport and inspect the server task's exit. A
    /// normal EOF is success; a returned error is kept in memory for the canary
    /// scan, while a panic or cancellation is an abnormal benchmark failure.
    pub async fn shutdown(self) -> anyhow::Result<Option<String>> {
        let Self {
            writer,
            reader,
            _server,
            ..
        } = self;
        drop(writer);
        drop(reader);
        match _server.await {
            Ok(Ok(())) => Ok(None),
            Ok(Err(error)) => Ok(Some(error.to_string())),
            Err(error) if error.is_cancelled() => {
                anyhow::bail!("MCP server task was cancelled")
            }
            Err(error) if error.is_panic() => {
                anyhow::bail!("MCP server task panicked")
            }
            Err(_) => anyhow::bail!("MCP server task exited abnormally"),
        }
    }

    pub async fn call(&mut self, tool: &str, arguments: Value) -> anyhow::Result<(String, u128)> {
        self.call_with_timeout(tool, arguments, MCP_CALL_TIMEOUT)
            .await
    }

    async fn call_with_timeout(
        &mut self,
        tool: &str,
        arguments: Value,
        timeout: std::time::Duration,
    ) -> anyhow::Result<(String, u128)> {
        // Full-path timing starts before request construction and JSON encoding,
        // and stops only after response decoding, parsing, and result extraction.
        let start = Instant::now();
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
        let response = {
            let writer = &mut self.writer;
            let reader = &mut self.reader;
            let request_response = async {
                // Never echo the request line: it carries the tool arguments,
                // which may include a message body or recipient.
                writer.write_all(line.as_bytes()).await?;
                writer.flush().await?;
                let mut response = String::new();
                reader.read_line(&mut response).await?;
                Ok::<_, io::Error>(response)
            };
            tokio::time::timeout(timeout, request_response)
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "MCP tools/call timed out after {} seconds",
                        timeout.as_secs()
                    )
                })??
        };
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
        let full_path_micros = start.elapsed().as_micros();
        Ok((text, full_path_micros))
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
    if mode != BenchMode::Offline && key.tool == "send_message" {
        anyhow::bail!(
            "send_message is unsupported in online/e2e fixture-only skeleton modes; use --scenario status or --mode offline"
        );
    }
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
                json!({
                    "channel": "fake",
                    "conversation_id": "bench-conversation",
                    // This body stays in memory. The same marker is scanned in
                    // every artifact, so any persisted copy fails the run.
                    "text": BENCH_CANARY_TEXT
                })
            }
            "desktop_status" => json!({ "connector": "wechat" }),
            other => anyhow::bail!("unknown benchmark tool: {other}"),
        };
        let (text, full_path_micros) = client.call(&key.tool, arguments).await?;
        if index >= warmup {
            results.push(TimedSample {
                full_path_micros,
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn shutdown_propagates_a_server_error_after_the_last_response() {
        let (harness_side, server_side) = duplex(1 << 20);
        let (server_reader, server_writer) = tokio::io::split(server_side);
        let (client_reader, client_writer) = tokio::io::split(harness_side);
        let server: JoinHandle<anyhow::Result<()>> = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            let mut writer = server_writer;
            writer
                .write_all(
                    br#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}
"#,
                )
                .await?;
            writer.flush().await?;
            Err::<(), _>(anyhow::anyhow!("late server failure"))
        });
        let mut client = McpClient {
            writer: client_writer,
            reader: BufReader::new(client_reader),
            id: 0,
            _server: server,
        };

        let (text, _) = client.call("ping", json!({})).await.unwrap();
        assert_eq!(text, "ok");
        let log = client.shutdown().await.unwrap();
        assert_eq!(log.as_deref(), Some("late server failure"));
    }

    #[tokio::test]
    async fn call_times_out_when_the_server_never_responds() {
        let (harness_side, server_side) = duplex(1 << 20);
        let (server_reader, server_writer) = tokio::io::split(server_side);
        let (client_reader, client_writer) = tokio::io::split(harness_side);
        let server: JoinHandle<anyhow::Result<()>> = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            // Hold the write half and the read half open, never answering.
            // Shutdown aborts this stalled task after the outer watchdog fires.
            let _keep_write_half = server_writer;
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(())
        });
        let mut client = McpClient {
            writer: client_writer,
            reader: BufReader::new(client_reader),
            id: 0,
            _server: server,
        };

        let timeout = std::time::Duration::from_millis(20);
        let error = tokio::time::timeout(
            timeout * 4,
            client.call_with_timeout("ping", json!({}), timeout),
        )
        .await
        .expect("the outer watchdog must not fire")
        .unwrap_err();
        assert!(error.to_string().contains("MCP tools/call timed out"));
        client._server.abort();
        let _ = client._server.await;
    }

    #[tokio::test]
    async fn shutdown_rejects_a_panicked_server_task() {
        let (harness_side, server_side) = duplex(1 << 20);
        let (server_reader, server_writer) = tokio::io::split(server_side);
        let (client_reader, client_writer) = tokio::io::split(harness_side);
        let server: JoinHandle<anyhow::Result<()>> = tokio::spawn(async move {
            drop(server_reader);
            drop(server_writer);
            panic!("server panic after last response");
        });
        let client = McpClient {
            writer: client_writer,
            reader: BufReader::new(client_reader),
            id: 0,
            _server: server,
        };

        let error = client.shutdown().await.unwrap_err();
        assert!(error.to_string().contains("MCP server task panicked"));
    }
}
