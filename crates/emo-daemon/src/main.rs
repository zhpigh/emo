use std::io;

use clap::{Parser, Subcommand};
use emo_daemon::{EmoPaths, IpcClient, ServerConfig, start};

#[derive(Debug, Parser)]
#[command(
    name = "emo-daemon",
    version,
    about = "Resident channel and memory owner"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run in the foreground.
    Run {
        #[arg(long)]
        home: Option<std::path::PathBuf>,
    },
    /// Ask the running daemon to stop.
    Stop {
        #[arg(long)]
        home: Option<std::path::PathBuf>,
    },
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() -> Result<(), Box<dyn std::error::Error>> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() -> Result<(), Box<dyn std::error::Error>> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .init();
    match Args::parse().command {
        Command::Run { home } => {
            let paths = home.map_or_else(EmoPaths::discover, EmoPaths::from_home);
            let channels = match emo_channel_feishu::from_env().await {
                Ok(Some(channel)) => vec![channel],
                Ok(None) => Vec::new(),
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Feishu configuration is invalid: {error}"
                    ))
                    .into());
                }
            };
            let handle = start(paths, ServerConfig::default(), channels)
                .await
                .map_err(|error| io::Error::other(error.to_string()))?;
            eprintln!(
                "emo-daemon ready at {} (no message persistence)",
                handle.socket_path.display()
            );
            wait_for_shutdown_signal().await?;
            eprintln!("emo-daemon stopping");
            handle.shutdown().await?;
        }
        Command::Stop { home } => {
            let paths = home.map_or_else(EmoPaths::discover, EmoPaths::from_home);
            let client = IpcClient::new(&paths);
            if client.ping().await.is_err() {
                return Err(
                    io::Error::new(io::ErrorKind::NotFound, "daemon is not running").into(),
                );
            }
            match client.request(emo_daemon::ipc::Command::Stop).await {
                Ok(_) => println!("emo-daemon stopping"),
                Err(error) => return Err(io::Error::other(error.to_string()).into()),
            }
        }
    }
    Ok(())
}
