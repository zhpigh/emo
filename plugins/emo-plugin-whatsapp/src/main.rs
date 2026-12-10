//! Standalone personal WhatsApp Channel Plugin Protocol v1 binary.
//!
//! Transport selection (`EMO_WHATSAPP_MODE=auto` by default):
//! 1. Priority 1: Already-logged-in local macOS `WhatsApp.app` (zero re-login,
//!    background ScreenCaptureKit + Vision OCR reads, Notification Center live push).
//! 2. Priority 2: Isolated headless Chromium WhatsApp Web engine over loopback CDP
//!    with `$EMO_HOME/browser-profiles/whatsapp` (`0700`) and Multi-Device QR auth.
//!
//! Zero message bodies are ever persisted to emo storage or written to logs.

use tokio::io::{BufReader, stdin, stdout};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let reader = BufReader::new(stdin());
    let writer = stdout();
    let _ = emo_plugin_whatsapp::run_protocol(reader, writer).await;
}
