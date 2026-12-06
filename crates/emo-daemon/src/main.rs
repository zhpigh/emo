use std::io;

use clap::{Parser, Subcommand};
use emo_core::Policy;
use emo_daemon::confirmation::confirmation_key_from_env;
use emo_daemon::{ChannelSource, EmoPaths, IpcClient, ServerConfig, start_with_channels};
use emo_plugin_host::PluginManager;
use emo_webhook::WebhookConfig;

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

fn comma_list(name: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    match std::env::var(name) {
        Ok(value) => Ok(value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()),
        Err(std::env::VarError::NotPresent) => Ok(Vec::new()),
        Err(error) => Err(Box::new(error)),
    }
}

fn policy_from_env() -> Result<Policy, Box<dyn std::error::Error>> {
    let allow_send = match std::env::var("EMO_ALLOW_SEND") {
        Ok(value) => match value.as_str() {
            "1" | "true" | "TRUE" => true,
            "0" | "false" | "FALSE" => false,
            other => {
                return Err(io::Error::other(format!(
                    "EMO_ALLOW_SEND must be 0/1/true/false, got {other}"
                ))
                .into());
            }
        },
        Err(std::env::VarError::NotPresent) => false,
        Err(error) => return Err(Box::new(error)),
    };
    Ok(Policy {
        allow_send,
        allowed_channels: comma_list("EMO_ALLOWED_CHANNELS")?,
        allowed_conversations: comma_list("EMO_ALLOWED_CONVERSATIONS")?,
        ..Policy::default()
    })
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
            // The webhook ingress remains available, but channel-specific adapters
            // are loaded only through independently installed runtime plugins.
            let webhook = WebhookConfig::from_env()?;
            let config = ServerConfig {
                policy: policy_from_env()?,
                webhook,
                line_send_confirmation_key: confirmation_key_from_env()?,
                ..ServerConfig::default()
            };
            let plugin_root = paths.root.join("plugins");
            // Plugin discovery runs inside the daemon's exclusive home lock. A
            // concurrent `emo plugin enable|disable|remove` therefore either
            // completes before the daemon owns the home or fails, and the
            // daemon never observes a half-applied plugin state.
            let source = ChannelSource::Factory(Box::new(move || {
                let plugins = PluginManager::new(plugin_root, env!("CARGO_PKG_VERSION"));
                let channels = plugins.enabled_channels().map_err(|error| {
                    io::Error::other(format!(
                        "installed channel plugin validation failed: {error}"
                    ))
                })?;
                let enabled: Vec<String> = channels
                    .iter()
                    .map(|channel| channel.id().to_owned())
                    .collect();
                emo_daemon::staged::warn_unbacked_staged_adapters(&enabled);
                Ok(channels)
            }));
            let handle = start_with_channels(paths, config, source)
                .await
                .map_err(|error| io::Error::other(error.to_string()))?;
            eprintln!(
                "emo-daemon ready at {} (no message persistence)",
                handle.socket_path.display()
            );
            let mut handle = handle;
            tokio::select! {
                signal = wait_for_shutdown_signal() => {
                    signal?;
                    eprintln!("emo-daemon stopping");
                    handle.shutdown().await?;
                }
                result = handle.wait_closed() => {
                    return Err(io::Error::other(format!(
                        "emo-daemon stopped unexpectedly: {}",
                        result.err().map_or_else(|| "listener closed".to_owned(), |error| error.to_string())
                    )).into());
                }
            }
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
