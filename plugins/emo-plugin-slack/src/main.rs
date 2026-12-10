//! Standalone Slack Socket Mode + Web API Channel Plugin Protocol v1 binary.
//! Connects outbound via official `apps.connections.open` + Socket Mode
//! WebSocket and sends via `chat.postMessage`. Never persists message bodies.

use tokio::io::{BufReader, stdin, stdout};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let reader = BufReader::new(stdin());
    let writer = stdout();
    let _ = emo_plugin_slack::run_protocol(reader, writer).await;
}
