//! Standalone Telegram Bot API Channel Plugin Protocol v1 binary.
//! Connects outbound via official Bot API long polling (`getUpdates`) and
//! `sendMessage`. Never persists message bodies or logs bot token URLs.

use tokio::io::{BufReader, stdin, stdout};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let reader = BufReader::new(stdin());
    let writer = stdout();
    let _ = emo_plugin_telegram::run_protocol(reader, writer).await;
}
