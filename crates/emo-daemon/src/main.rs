use std::io;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use emo_core::Policy;
use emo_daemon::confirmation::confirmation_key_from_env;
use emo_daemon::{ChannelSource, EmoPaths, IpcClient, ServerConfig, start_with_channels};
use emo_webhook::{WebhookConfig, WebhookRegistry};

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
        /// Refuse startup before loading connectors unless this contract is supported.
        #[arg(long)]
        require_desktop_contract: Option<String>,
    },
    /// Ask the running daemon to stop; the acknowledgement does not prove exit.
    Stop {
        #[arg(long)]
        home: Option<std::path::PathBuf>,
    },
    /// Check whether the existing home lock can be acquired, without starting a daemon.
    CheckStopped {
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

/// Build the shared WeChat Customer Service runtime when the private ingress
/// carries a WeChat Customer Service connection.
///
/// The runtime handle is created before the channel set exists, so the
/// callback adapter can already be registered with the private ingress. The
/// handle is empty until the channel factory installs the connection's parts
/// into it; a callback that arrives before that is refused as unavailable
/// rather than acknowledged against a half-initialized connection.
fn wechat_kf_runtime(
    registry: &WebhookRegistry,
) -> Result<Option<Arc<emo_channel_wechat_kf::WeChatKfRuntime>>, Box<dyn std::error::Error>> {
    let Some(diagnostic) = registry
        .diagnostics()
        .into_iter()
        .find(|diagnostic| diagnostic.profile.channel == emo_channel_wechat_kf::CHANNEL_ID)
    else {
        return Ok(None);
    };
    let connection_id = diagnostic.profile.connection_id;
    Ok(Some(emo_channel_wechat_kf::WeChatKfRuntime::empty(
        connection_id,
    )))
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

/// The webhook connection id of the single configured WhatsApp profile.
///
/// The contact registry is scoped by connection id and phone-number id, so
/// the outbound channel needs to know which connection its inbound arrives on.
/// A daemon with no WhatsApp profile has no WhatsApp contact identity at all.
fn whatsapp_connection_id(registry: &emo_webhook::WebhookRegistry) -> String {
    registry
        .diagnostics()
        .into_iter()
        .find(|diagnostic| diagnostic.profile.channel == "whatsapp")
        .map(|diagnostic| diagnostic.profile.connection_id)
        .unwrap_or_default()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .init();
    match Args::parse().command {
        Command::Run {
            home,
            require_desktop_contract,
        } => {
            if require_desktop_contract
                .is_some_and(|contract| contract != emo_daemon::ipc::WECHAT_DETECTION_ONLY)
            {
                return Err(io::Error::other("unsupported daemon desktop contract").into());
            }
            let paths = home.map_or_else(EmoPaths::discover, EmoPaths::from_home);
            // The webhook ingress remains available. Feishu and WeCom channels
            // load only through independently installed runtime plugins; email
            // stays host-native per ADR 0015, and the remaining base adapters
            // keep their host-native load path until wrappers exist.
            let mut webhook = WebhookConfig::from_env()?;
            emo_channel_xiaohongshu::register(&mut webhook.registry)?;
            // The contact registry is memory-only and shared between the
            // inbound adapter and the outbound channel. The adapter records
            // the sender of every verified inbound message; the channel
            // resolves that opaque contact reference to the canonical phone
            // target when the owner confirms a send. It is never persisted.
            let whatsapp_contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
            let whatsapp_connection_id = whatsapp_connection_id(&webhook.registry);
            let whatsapp_adapter = emo_channel_whatsapp::WhatsAppWebhookAdapter::with_contacts(
                Arc::clone(&whatsapp_contacts),
            );
            for diagnostic in webhook.registry.diagnostics() {
                if diagnostic.profile.channel == "whatsapp" {
                    webhook.registry.register_adapter(
                        &diagnostic.profile.connection_id,
                        whatsapp_adapter.clone(),
                    )?;
                }
            }
            // The WeChat Customer Service callback half and its channel half
            // must share one transport and one per-person state. The ingress
            // is part of the daemon's configuration and is therefore built
            // here, before the channel set exists. The runtime handle bridges
            // that ordering: the callback adapter resolves the connection's
            // parts through the handle, and the channel factory installs them
            // while the daemon owns the exclusive home lock.
            let wechat_kf_runtime = wechat_kf_runtime(&webhook.registry)?;
            if let Some(runtime) = wechat_kf_runtime.as_ref() {
                let adapter: Arc<dyn emo_webhook::WebhookAdapter> =
                    emo_channel_wechat_kf::WeChatKfWebhookAdapter::with_runtime_handle(
                        runtime.clone(),
                    );
                for diagnostic in webhook.registry.diagnostics() {
                    if diagnostic.profile.channel == emo_channel_wechat_kf::CHANNEL_ID {
                        webhook
                            .registry
                            .register_adapter(&diagnostic.profile.connection_id, adapter.clone())?;
                    }
                }
            }
            let config = ServerConfig {
                policy: policy_from_env()?,
                webhook,
                line_send_confirmation_key: confirmation_key_from_env()?,
                whatsapp_contacts: Arc::clone(&whatsapp_contacts),
                ..ServerConfig::default()
            };
            let plugin_root = paths.root.join("plugins");
            let factory_paths = paths.clone();
            let factory_runtime = wechat_kf_runtime.clone();
            // Plugin discovery and host-native construction run inside the
            // daemon's exclusive home lock. A concurrent
            // `emo plugin enable|disable|remove` therefore either completes
            // before the daemon owns the home or fails, and the daemon never
            // observes a half-applied plugin state. A channel id supplied by
            // both paths fails closed instead of loading twice.
            let source = ChannelSource::Factory(Box::new(move || {
                if let Some(runtime) = factory_runtime.as_ref() {
                    // Installing the official configuration performs no
                    // network I/O and reads only the daemon's environment.
                    emo_channel_wechat_kf::install_from_env(runtime)?;
                }
                emo_daemon::host_channels::load_channels(
                    plugin_root,
                    &factory_paths,
                    Arc::clone(&whatsapp_contacts),
                    whatsapp_connection_id.clone(),
                    factory_runtime.clone(),
                )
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
            match client.request(emo_daemon::ipc::Command::Stop).await {
                Ok(emo_daemon::ResponseBody::Stopping) => {
                    println!("emo-daemon stopping (request acknowledged; exit not verified)");
                }
                Ok(_) => return Err(io::Error::other("unexpected daemon stop response").into()),
                Err(error) => return Err(io::Error::other(error.to_string()).into()),
            }
        }
        Command::CheckStopped { home } => {
            let paths = home.map_or_else(EmoPaths::discover, EmoPaths::from_home);
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(paths.lock())?;
            let _lock = emo_daemon::ExclusiveFileLock::try_lock_file(file)?;
            println!(
                "home lock is free at the time of this check; verify the old process has also exited"
            );
        }
    }
    Ok(())
}
