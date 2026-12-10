//! Standalone Telegram Personal Account Channel Plugin Protocol v1 binary.
//!
//! Priority 1 (`mode=auto` default): zero-relogin detection of a signed-in local
//! `Telegram.app` / `Telegram Lite.app` desktop client.
//! Priority 2 (`mtproto`): official open-source Telegram Personal MTProto User API
//! (`grammers-client`) with QR or phone+code/2FA login and auth-key-only 0600 session
//! storage (zero message bodies on disk).

use tokio::io::{BufReader, stdin, stdout};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let reader = BufReader::new(stdin());
    let writer = stdout();
    let _ = emo_plugin_telegram::run_protocol(reader, writer).await;
}
