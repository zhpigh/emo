use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::{Args, Parser, Subcommand};
use emo_cli::setup;
use emo_core::{MessageView, OutboundMessage};
use emo_daemon::{Command as DaemonCommand, EmoPaths, IpcClient, ResponseBody, ensure_running};
use emo_plugin_host::PluginManager;
use emo_store::FactStore;
use fs2::FileExt;

#[derive(Debug, Parser)]
#[command(name = "emo", version, about = "Local Harness channel bridge")]
struct Cli {
    #[arg(long, global = true, env = "EMO_HOME")]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Detect local Harnesses and install emo MCP configuration and guide.
    Setup {
        #[arg(long)]
        dry_run: bool,
    },
    /// Send a text message or local file.
    Send(SendArgs),
    /// Read messages from the daemon's in-memory ring.
    Recv(RecvArgs),
    /// Report desktop connector state without reading any message content.
    DesktopStatus {
        #[arg(long, default_value = "wechat")]
        connector: String,
    },
    /// List visible conversations from an unlocked, permitted desktop connector.
    DesktopConversations {
        #[arg(long, default_value = "wechat")]
        connector: String,
    },
    /// Read only the active desktop conversation; no history export.
    DesktopConversation {
        #[arg(long, default_value = "wechat")]
        connector: String,
        #[arg(long)]
        target: String,
    },
    /// Audit daemon state and the no-message-persistence invariant.
    Doctor,
    /// Manage local, explicitly trusted plugins.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
}

#[derive(Debug, Subcommand)]
enum PluginCommand {
    /// List locally installed plugins.
    List,
    /// Install a plugin from an explicit local package directory.
    Install { path: PathBuf },
    /// Remove a disabled local plugin while the daemon is stopped.
    Remove { id: String },
    /// Enable a locally installed plugin while the daemon is stopped.
    Enable { id: String },
    /// Disable a plugin while the daemon is stopped.
    Disable { id: String },
    /// Show a plugin manifest and effective enabled state.
    Info { id: String },
}

#[derive(Debug, Args)]
struct SendArgs {
    #[arg(long)]
    channel: String,
    #[arg(long = "to")]
    conversation_id: String,
    #[arg(long, conflicts_with = "file")]
    text: Option<String>,
    #[arg(long, conflicts_with = "text")]
    file: Option<PathBuf>,
    #[arg(long)]
    reply_to: Option<String>,
}

#[derive(Debug, Args)]
struct RecvArgs {
    #[arg(long)]
    conversation: Option<String>,
    #[arg(long)]
    after: Option<String>,
    #[arg(long, default_value_t = 50)]
    limit: usize,
    #[arg(long)]
    wait: bool,
    #[arg(long, default_value_t = 0)]
    timeout: u64,
    #[arg(long)]
    json: bool,
    #[arg(long, conflicts_with = "json")]
    ids_only: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("emo: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let paths = cli
        .home
        .clone()
        .map_or_else(EmoPaths::discover, EmoPaths::from_home);
    match cli.command {
        Command::Setup { dry_run } => {
            let home = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("could not determine the user home directory"))?;
            let path_entries = setup::path_entries_from_env();
            let mcp_command = setup::resolve_mcp_command(&path_entries).unwrap_or_else(|| {
                PathBuf::from(format!("emo-mcp{}", std::env::consts::EXE_SUFFIX))
            });
            let options = setup::SetupOptions::from_env(
                home,
                paths.root.clone(),
                mcp_command,
                setup::resolve_daemon_command(&path_entries),
                path_entries,
                dry_run,
            );
            let plugins = PluginManager::new(paths.root.join("plugins"), env!("CARGO_PKG_VERSION"));
            let mut report = setup::plan_with_plugins(&options, &plugins).await?;
            if dry_run {
                println!("dry run: no files written; EMO_HOME and the daemon were not probed");
                setup::print_report(&report);
                return Ok(());
            }

            // The daemon owns the exclusive home lock and initializes the
            // task-fact store before Harness config may be written.
            let client = ensure_running(&paths).await.map_err(|error| {
                anyhow::anyhow!(
                    "daemon startup failed: {error:#}. Build the workspace and ensure \
                     emo-daemon is on PATH or set EMO_DAEMON_BIN. No Harness config was written."
                )
            })?;
            setup::verify_mcp_surface(&options.mcp_command, &options.emo_home)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "MCP verification failed: {error:#}. The emo-mcp binary did not answer \
                         initialize. No Harness config was written."
                    )
                })?;
            setup::apply(&mut report)?;
            setup::print_report(&report);
            println!("daemon ready at {}", paths.socket().display());
            print_channel_summary(&client).await?;
            Ok(())
        }
        Command::Send(args) => {
            let client = ensure_running(&paths).await?;
            let (body_base64, file_name) = match (args.text, args.file) {
                (Some(text), None) => (BASE64.encode(text.as_bytes()), None),
                (None, Some(path)) => {
                    let root = std::env::var_os("EMO_SEND_ROOT")
                        .map(PathBuf::from)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "--file is disabled: set EMO_SEND_ROOT to an allowed directory"
                            )
                        })?;
                    let file_name = path
                        .file_name()
                        .and_then(|value| value.to_str())
                        .ok_or_else(|| anyhow::anyhow!("file path has no valid file name"))?
                        .to_owned();
                    let outbound = OutboundMessage::file_with_root(
                        &args.channel,
                        &args.conversation_id,
                        path,
                        Some(&root),
                    )?;
                    (BASE64.encode(outbound.body.as_bytes()), Some(file_name))
                }
                _ => anyhow::bail!("provide exactly one of --text or --file"),
            };
            let response = client
                .request(DaemonCommand::SendMessage {
                    channel: args.channel,
                    conversation_id: args.conversation_id,
                    body_base64,
                    file_name,
                    reply_to: args.reply_to,
                })
                .await?;
            match response {
                ResponseBody::Sent { sent } => println!("{}", serde_json::to_string_pretty(&sent)?),
                _ => anyhow::bail!("unexpected send response"),
            }
            Ok(())
        }
        Command::Recv(args) => {
            let client = ensure_running(&paths).await?;
            let start = Instant::now();
            loop {
                let response = client
                    .request(DaemonCommand::ReadMessages {
                        conversation_id: args.conversation.clone(),
                        after: args.after.clone(),
                        limit: Some(args.limit),
                    })
                    .await?;
                let messages = match response {
                    ResponseBody::Messages { messages } => messages,
                    _ => anyhow::bail!("unexpected read response"),
                };
                if !messages.is_empty() {
                    print_messages(&messages, args.json, args.ids_only)?;
                    return Ok(());
                }
                if !args.wait
                    || (args.timeout > 0 && start.elapsed() >= Duration::from_secs(args.timeout))
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        Command::DesktopStatus { connector } => {
            let client = ensure_running(&paths).await?;
            let response = client
                .request(DaemonCommand::DesktopStatus { connector })
                .await?;
            let ResponseBody::DesktopStatus { status } = response else {
                anyhow::bail!("unexpected desktop status response");
            };
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        Command::DesktopConversations { connector } => {
            let client = ensure_running(&paths).await?;
            let response = client
                .request(DaemonCommand::ListDesktopConversations { connector })
                .await?;
            let ResponseBody::DesktopConversations {
                status,
                conversations,
                error,
            } = response
            else {
                anyhow::bail!("unexpected desktop conversations response");
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": status,
                    "conversations": conversations,
                    "error": error,
                }))?
            );
            Ok(())
        }
        Command::DesktopConversation { connector, target } => {
            let client = ensure_running(&paths).await?;
            let response = client
                .request(DaemonCommand::ReadDesktopConversation {
                    connector,
                    target_id: target,
                })
                .await?;
            let ResponseBody::DesktopConversation {
                status,
                conversation,
                error,
            } = response
            else {
                anyhow::bail!("unexpected desktop conversation response");
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": status,
                    "conversation": conversation,
                    "error": error,
                }))?
            );
            Ok(())
        }
        Command::Doctor => {
            doctor(&paths).await?;
            Ok(())
        }
        Command::Plugin { command } => {
            manage_plugin(&paths, command)?;
            Ok(())
        }
    }
}

fn manage_plugin(paths: &EmoPaths, command: PluginCommand) -> anyhow::Result<()> {
    let manager = PluginManager::new(paths.root.join("plugins"), env!("CARGO_PKG_VERSION"));
    match command {
        PluginCommand::List => {
            for plugin in manager.list()? {
                println!(
                    "{} {} {:?} {}",
                    plugin.manifest.id,
                    plugin.manifest.version,
                    plugin.manifest.plugin_type,
                    if plugin.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
            }
        }
        PluginCommand::Install { path } => {
            let plugin = manager.install(&path)?;
            println!(
                "installed {} {}; disabled until explicitly enabled",
                plugin.manifest.id, plugin.manifest.version
            );
        }
        PluginCommand::Remove { id } => {
            let _daemon_stopped = require_stopped_daemon(paths)?;
            manager.remove(&id)?;
            println!("removed {id}");
        }
        PluginCommand::Enable { id } => {
            let _daemon_stopped = require_stopped_daemon(paths)?;
            manager.enable(&id)?;
            println!("enabled {id}; start emo-daemon to apply");
        }
        PluginCommand::Disable { id } => {
            let _daemon_stopped = require_stopped_daemon(paths)?;
            manager.disable(&id)?;
            println!("disabled {id}");
        }
        PluginCommand::Info { id } => {
            let plugin = manager.info(&id)?;
            let mut manifest = serde_json::to_value(plugin.manifest)?;
            if let Some(object) = manifest.as_object_mut() {
                object.insert("enabled".into(), plugin.enabled.into());
            }
            println!("{}", serde_json::to_string_pretty(&manifest)?);
        }
    }
    Ok(())
}

fn require_stopped_daemon(paths: &EmoPaths) -> anyhow::Result<std::fs::File> {
    paths.prepare()?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.lock())?;
    lock.try_lock_exclusive().map_err(|_| {
        anyhow::anyhow!("stop emo-daemon before enabling, disabling, or removing plugins")
    })?;
    Ok(lock)
}

fn print_messages(
    messages: &[MessageView],
    json_output: bool,
    ids_only: bool,
) -> anyhow::Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(messages)?);
        return Ok(());
    }
    for message in messages {
        let envelope = &message.envelope;
        if ids_only {
            println!("{}", serde_json::to_string(envelope)?);
            continue;
        }
        println!(
            "[{}] {} {} {}",
            envelope.timestamp, envelope.source, envelope.conversation_id, envelope.message_id
        );
        if let Some(text) = &message.text {
            println!("{}", safe_terminal_text(text));
        }
    }
    Ok(())
}

fn safe_terminal_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_control() && character != '\n' && character != '\t' {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
    output
}

async fn doctor(paths: &EmoPaths) -> anyhow::Result<()> {
    let client = ensure_running(paths).await?;
    let store = FactStore::open(paths.database())?;
    let columns = store.table_columns()?;
    let forbidden = [
        "body",
        "content",
        "payload",
        "text",
        "raw_message",
        "message_body",
    ];
    let bad: Vec<_> = columns
        .iter()
        .filter(|(name, _)| {
            let lowered = name.to_ascii_lowercase();
            forbidden
                .iter()
                .any(|term| lowered == *term || lowered.ends_with(&format!("_{term}")))
        })
        .map(|(name, _)| name)
        .collect();
    if !bad.is_empty() {
        anyhow::bail!(
            "no message persistence: FAIL (forbidden columns: {})",
            bad.iter()
                .map(|name| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let ResponseBody::Status {
        ring, task_facts, ..
    } = client.request(DaemonCommand::Status).await?
    else {
        anyhow::bail!("unexpected status response");
    };
    let ResponseBody::Channels { channels } = client.request(DaemonCommand::ListChannels).await?
    else {
        anyhow::bail!("unexpected channels response");
    };
    let token_private = token_is_private(&paths.token())?;
    println!("no message persistence: PASS");
    println!(
        "  emo-store schema: references/status only ({} columns)",
        columns.len()
    );
    println!("  task facts: {task_facts}");
    println!(
        "  ring: {} messages, {} bytes (memory only)",
        ring.messages, ring.bytes
    );
    println!("  capability file private: {token_private}");
    if channels.is_empty() {
        println!("  channels: none configured");
    } else {
        println!("  channels:");
        for channel in channels {
            println!(
                "    {}: connected={} send_text={} send_file={} download={}",
                channel.id,
                channel.connected,
                channel.can_send_text,
                channel.can_send_file,
                channel.can_download
            );
        }
    }
    println!("promise: emo 客户端不持久化消息（平台自身行为不属于此承诺）");
    Ok(())
}

async fn print_channel_summary(client: &IpcClient) -> anyhow::Result<()> {
    let ResponseBody::Channels { channels } = client.request(DaemonCommand::ListChannels).await?
    else {
        return Ok(());
    };
    if channels.is_empty() {
        println!("channels: none configured");
        println!(
            "manual: install and enable a channel plugin, set its declared credentials in the \
             environment that starts emo-daemon, then run `emo-daemon stop` and `emo setup` again"
        );
    } else {
        let ids: Vec<&str> = channels.iter().map(|channel| channel.id.as_str()).collect();
        println!("channels: {}", ids.join(", "));
    }
    Ok(())
}

fn token_is_private(path: &std::path::Path) -> anyhow::Result<bool> {
    let metadata = std::fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(metadata.permissions().mode() & 0o077 == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Ok(true)
    }
}
