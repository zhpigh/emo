//! Standalone WhatsApp Cloud API Channel Plugin Protocol v1 binary.
//! Uses official WhatsApp Cloud Graph API outbound with a signed loopback-only
//! local ingress seam and memory-only opaque per-contact refs.

use tokio::io::{BufReader, stdin, stdout};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let reader = BufReader::new(stdin());
    let writer = stdout();
    let _ = emo_plugin_whatsapp::run_protocol(reader, writer).await;
}
