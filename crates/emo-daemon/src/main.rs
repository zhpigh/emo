use std::io;

use clap::{Parser, Subcommand};
use emo_core::{Channel, EmoError, Policy};
use emo_daemon::confirmation::confirmation_key_from_env;
use emo_daemon::{EmoPaths, IpcClient, ServerConfig, start};
use emo_webhook::WebhookConfig;
use std::sync::Arc;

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

fn append_optional_channel(
    channels: &mut Vec<Arc<dyn Channel>>,
    result: Result<Option<Arc<dyn Channel>>, EmoError>,
    channel_name: &'static str,
) {
    match result {
        Ok(Some(channel)) => channels.push(channel),
        Ok(None) => {}
        Err(_) => {
            // Configuration errors may contain user-provided values. Keep the
            // diagnostic generic and leave only this optional channel disabled.
            tracing::warn!(
                channel = channel_name,
                "channel configuration invalid; channel disabled"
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
            let mut channels = Vec::new();
            match emo_channel_feishu::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Feishu configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_dingtalk::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "DingTalk configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_discord::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Discord configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_qq::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(
                        io::Error::other(format!("QQ configuration is invalid: {error}")).into(),
                    );
                }
            }
            match emo_channel_wecom::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "WeCom configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_email::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "email configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_slack::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Slack configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_teams::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Microsoft Teams configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_telegram::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Telegram configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_viber::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Viber configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_googlechat::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Google Chat configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_line::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "LINE configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_whatsapp::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "WhatsApp Cloud configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_matrix::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Matrix configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_mastodon::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Mastodon configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_messenger::from_env() {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "Messenger configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            match emo_channel_wechat_desktop::from_env() {
                Ok(Some(channel)) => {
                    tracing::info!("WeChat desktop connector enabled (opt-in accessibility)");
                    channels.push(channel);
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "WeChat desktop configuration is invalid: {error}"
                    ))
                    .into());
                }
            }
            let mut webhook = WebhookConfig::from_env()?;
            emo_channel_xiaohongshu::register(&mut webhook.registry)?;
            append_optional_channel(
                &mut channels,
                emo_channel_x::from_env(paths.run_dir().join("x-poll-cursor.json")),
                "x",
            );
            let config = ServerConfig {
                policy: policy_from_env()?,
                webhook,
                line_send_confirmation_key: confirmation_key_from_env()?,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_optional_x_configuration_does_not_abort_channel_registration() {
        let mut channels = Vec::new();
        append_optional_channel(
            &mut channels,
            Err(EmoError::InvalidInput("invalid poll interval".into())),
            "x",
        );
        assert!(channels.is_empty());
    }
}
