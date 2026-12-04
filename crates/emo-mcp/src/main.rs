use emo_daemon::{EmoPaths, ensure_running};
use tokio::io::{stdin, stdout};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let paths = EmoPaths::discover();
    let client = match ensure_running(&paths).await {
        Ok(client) => client,
        Err(error) => {
            eprintln!("emo-mcp: daemon unavailable ({error}); tools will report the outage");
            emo_daemon::IpcClient::new(&paths)
        }
    };
    emo_mcp::serve(stdin(), stdout(), client).await
}
