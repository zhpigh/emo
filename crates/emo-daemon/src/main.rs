use std::io;

use clap::{Parser, Subcommand};
use emo_core::Policy;
use emo_daemon::{EmoPaths, IpcClient, ServerConfig, start};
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

fn warn_staged_channel_configuration() {
    for (channel, variables) in [
        (
            "dingtalk",
            &["EMO_DINGTALK_CLIENT_ID", "EMO_DINGTALK_CLIENT_SECRET"][..],
        ),
        ("qq", &["EMO_QQ_APP_ID", "EMO_QQ_CLIENT_SECRET"][..]),
        ("wechat", &["EMO_WECHAT_DESKTOP"][..]),
    ] {
        if variables
            .iter()
            .any(|name| std::env::var_os(name).is_some())
        {
            tracing::warn!(
                channel,
                "staged adapter configuration detected; no runtime plugin wrapper is loaded"
            );
        }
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
            warn_staged_channel_configuration();
            let plugins = PluginManager::new(paths.root.join("plugins"), env!("CARGO_PKG_VERSION"));
            let channels = plugins.enabled_channels().map_err(|error| {
                io::Error::other(format!(
                    "installed channel plugin validation failed: {error}"
                ))
            })?;
            // The webhook ingress remains available, but channel-specific adapters
            // are loaded only through independently installed runtime plugins.
            let webhook = WebhookConfig::from_env()?;
            let config = ServerConfig {
                policy: policy_from_env()?,
                webhook,
                ..ServerConfig::default()
            };
            let handle = start(paths, config, channels)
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
