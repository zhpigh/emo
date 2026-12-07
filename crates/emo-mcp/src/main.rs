use emo_daemon::{EmoPaths, ensure_running};
use tokio::io::{stdin, stdout};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let paths = EmoPaths::discover();
    let client = match ensure_running(&paths).await {
        Ok(client) => client,
        Err(error) => {
            eprintln!(
                "emo-mcp: daemon not verified ({error}); operational tools require verification"
            );
            // Keep discovery available and retry verification on each tool's
            // connection. The fallback client never skips the daemon contract.
            emo_daemon::IpcClient::new(&paths)
        }
    };
    emo_mcp::serve(stdin(), stdout(), client).await
}
