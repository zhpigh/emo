//! Standalone unified Email Channel Plugin Protocol v1 binary.
//! Includes built-in automatic provider discovery from email address domain
//! and official verified-TLS IMAP/SMTP transport with zero body disk persistence.

use tokio::io::{BufReader, stdin, stdout};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let reader = BufReader::new(stdin());
    let writer = stdout();
    let _ = emo_plugin_email::run_protocol(reader, writer).await;
}
