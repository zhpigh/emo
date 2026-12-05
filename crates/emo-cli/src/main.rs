use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, error::ErrorKind};
use emo_api::{Application, Data, Operation, Outbound, ReadRequest, SendRequest, failure, success};
use emo_audit::AuditOptions;
use emo_audit::model::AuditMode;
use emo_cli::setup;
use emo_core::{EmoError, MessageView};
use emo_daemon::{EmoPaths, ResponseBody, ensure_running};
use emo_store::FactStore;

#[derive(Debug, Parser)]
#[command(name = "emo", version, about = "Local Harness channel bridge")]
struct Cli {
    #[arg(long, global = true, env = "EMO_HOME")]
    home: Option<PathBuf>,
    /// Print a stable JSON envelope instead of human-readable text.
    #[arg(long, global = true)]
    json: bool,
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
    /// Report resident daemon status.
    Status,
    /// List configured channel capabilities.
    Channels,
    /// List fixture-verified local stdio adapters, or check one adapter id.
    Harness {
        #[command(subcommand)]
        action: HarnessAction,
    },
    /// Send a text message or local file.
    Send(SendArgs),
    /// Read messages from the daemon's in-memory ring.
    Recv(RecvArgs),
    /// Cancel an active daemon-side wait by its caller-supplied id.
    CancelWait {
        #[arg(long)]
        wait_id: String,
    },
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
    /// Read-only audit command family.
    Audit(AuditArgs),
    /// Offline email onboarding helpers. These never start the daemon or use
    /// the network; providers remain internal details of the single email channel.
    Email {
        #[command(subcommand)]
        command: EmailCommand,
    },
}

#[derive(Debug, Args)]
struct AuditArgs {
    #[command(subcommand)]
    command: AuditCommand,
}

#[derive(Debug, Subcommand)]
enum AuditCommand {
    /// Inspect isolation boundaries without changing system state.
    Isolation(IsolationArgs),
}

#[derive(Debug, Args)]
struct IsolationArgs {
    /// Static inspects source and directory metadata; host adds read-only probes
    /// and fails closed when host evidence is unverified.
    #[arg(long, default_value = "static", value_enum)]
    mode: AuditMode,
    /// Repository root to inspect (defaults to the workspace that built emo).
    #[arg(long, value_name = "PATH")]
    source_root: Option<PathBuf>,
    /// Explicit trace directory; must exist and be private when supplied.
    #[arg(long, value_name = "PATH")]
    trace_dir: Option<PathBuf>,
    /// Guard file. An explicit guard gates the command.
    #[arg(long, value_name = "PATH")]
    guard: Option<PathBuf>,
    /// Committed baseline report for a strict lower-is-better ratchet.
    #[arg(long, value_name = "PATH")]
    baseline: Option<PathBuf>,
    /// Write the metadata-only JSON report to a file.
    #[arg(long, value_name = "PATH")]
    out: Option<PathBuf>,
    /// Gate an ungated static run on violations; host mode always gates
    /// unverified evidence.
    #[arg(long)]
    fail_on_violation: bool,
}

#[derive(Debug, Subcommand)]
enum EmailCommand {
    /// Discover a provider using only the local, reviewed registry.
    Discover {
        /// Address, `-`, or omitted to read one line from stdin.
        address: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HarnessAction {
    List,
    Show { id: String },
}

#[derive(Debug, Args)]
struct SendArgs {
    #[arg(long)]
    channel: String,
    #[arg(long = "to")]
    conversation_id: String,
    /// Legacy: the message body. Prefer --text-stdin so the body never
    /// reaches argv or shell history.
    #[arg(long, conflicts_with_all = ["file", "text_stdin"])]
    text: Option<String>,
    #[arg(long, conflicts_with_all = ["text", "text_stdin"])]
    file: Option<PathBuf>,
    /// Read the message body from stdin.
    #[arg(long, conflicts_with_all = ["text", "file"])]
    text_stdin: bool,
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
    /// Wait server-side for a matching message instead of returning at once.
    #[arg(long)]
    wait: bool,
    /// Wait deadline in seconds. Requires --wait.
    #[arg(long, default_value_t = 0, requires = "wait")]
    timeout: u64,
    /// Caller-supplied wait id, so another `emo cancel-wait` call can cancel it.
    #[arg(long, requires = "wait")]
    wait_id: Option<String>,
    #[arg(long)]
    ids_only: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let json = std::env::args_os().skip(1).any(|arg| arg == "--json");
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            error.exit();
        }
        Err(error) => {
            let operation = Operation::Unknown;
            let request_id = emo_api::new_request_id(operation);
            if json {
                report_failure(
                    true,
                    operation,
                    &request_id,
                    &EmoError::InvalidInput("invalid command line".into()),
                );
            } else {
                let _ = error.print();
            }
            return ExitCode::from(emo_api::exit::USAGE);
        }
    };
    let operation = operation_for(&cli.command);
    let request_id = emo_api::new_request_id(operation);
    match run(cli, operation, &request_id).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report_failure(json, operation, &request_id, &error);
            ExitCode::from(emo_api::exit_code(&error))
        }
    }
}

/// Human and machine output never share a stream: JSON successes go to stdout,
/// JSON failures go to stderr, and human diagnostics always go to stderr.
fn report_failure(json: bool, operation: Operation, request_id: &str, error: &EmoError) {
    if json {
        let envelope = failure(operation, error, request_id);
        eprintln!("{}", serde_json::to_string(&envelope).unwrap_or_default());
    } else {
        eprintln!("emo: {error}");
    }
}

fn operation_for(command: &Command) -> Operation {
    match command {
        Command::Setup { .. } => Operation::Setup,
        Command::Harness { .. } => Operation::Unknown,
        Command::Status => Operation::DaemonStatus,
        Command::Channels => Operation::ChannelsList,
        Command::Send(_) => Operation::MessagesSend,
        Command::Recv(args) if args.wait => Operation::MessagesWait,
        Command::Recv(_) => Operation::MessagesRead,
        Command::CancelWait { .. } => Operation::MessagesCancel,
        Command::Doctor => Operation::Doctor,
        Command::Audit(_) | Command::Email { .. } => Operation::Unknown,
        Command::DesktopStatus { .. } => Operation::DesktopStatus,
        Command::DesktopConversations { .. } => Operation::DesktopConversations,
        Command::DesktopConversation { .. } => Operation::DesktopConversation,
    }
}

async fn run(cli: Cli, operation: Operation, request_id: &str) -> Result<(), EmoError> {
    let json = cli.json;
    let paths = cli
        .home
        .clone()
        .map_or_else(EmoPaths::discover, EmoPaths::from_home);
    match cli.command {
        Command::Setup { dry_run } => {
            setup_command(&paths, dry_run).await?;
            Ok(())
        }
        Command::Status => {
            let app = Application::connect_with_request_id(&paths, operation, request_id).await?;
            let status = app.status().await?;
            let data = Data::Status(status);
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&success(operation, data, request_id))?
                );
            } else {
                print_status(&data);
            }
            Ok(())
        }
        Command::Channels => {
            let app = Application::connect_with_request_id(&paths, operation, request_id).await?;
            let channels = app.channels().await?;
            if json {
                let data = Data::Channels { channels };
                println!(
                    "{}",
                    serde_json::to_string(&success(operation, data, request_id))?
                );
            } else {
                print_channels(&channels);
            }
            Ok(())
        }
        Command::Harness { action } => {
            let adapters = emo_harness::ADAPTERS;
            match action {
                HarnessAction::List => {
                    for a in adapters {
                        println!("{}: {} (local stdio, user scope)", a.id, a.label);
                    }
                    println!("All other adapters: unsupported by setup.");
                }
                HarnessAction::Show { id } => {
                    let a = adapters.iter().find(|a| a.id == id).ok_or_else(|| {
                        EmoError::InvalidInput(
                            "unsupported Harness adapter; see `emo harness list`".into(),
                        )
                    })?;
                    println!(
                        "{}: local stdio, user scope\ndefault: ~/{}\nofficial docs: {}",
                        a.label, a.file, a.docs_url
                    );
                    if let Some(name) = a.location_override {
                        println!("location override: {name}");
                    }
                }
            }
            Ok(())
        }
        Command::Send(args) => {
            let app = Application::connect_with_request_id(&paths, operation, request_id).await?;
            let outbound = if args.text_stdin {
                Outbound::Text(read_stdin_text()?)
            } else if let Some(text) = args.text {
                Outbound::Text(text)
            } else if let Some(path) = args.file {
                let (_, file_name) = emo_api::resolve_outbound_file(&path)?;
                Outbound::File { path, file_name }
            } else {
                return Err(EmoError::InvalidInput(
                    "provide exactly one of --text, --text-stdin, or --file".into(),
                ));
            };
            let request = SendRequest {
                channel: args.channel,
                conversation_id: args.conversation_id,
                outbound,
                reply_to: args.reply_to,
            };
            let sent = app.send(&request).await?;
            if json {
                let data = Data::Sent { sent };
                println!(
                    "{}",
                    serde_json::to_string(&success(operation, data, request_id))?
                );
            } else {
                // Preserve the pre-Phase-1 human send representation.
                println!("{}", serde_json::to_string_pretty(&sent)?);
            }
            Ok(())
        }
        Command::Recv(args) => {
            let app = Application::connect_with_request_id(&paths, operation, request_id).await?;
            let request = ReadRequest {
                conversation_id: args.conversation.clone(),
                after: args.after.clone(),
                limit: Some(args.limit),
            };
            if args.wait {
                let timeout = Duration::from_secs(args.timeout.max(1));
                let outcome = match args.wait_id {
                    Some(wait_id) => app.wait_with_id(wait_id, &request, timeout).await?,
                    None => app.wait(&request, timeout).await?,
                };
                if json {
                    let data = Data::Wait {
                        messages: outcome.messages,
                        timed_out: outcome.timed_out,
                    };
                    println!(
                        "{}",
                        serde_json::to_string(&success(operation, data, request_id))?
                    );
                } else {
                    print_messages(&outcome.messages, args.ids_only);
                    if outcome.timed_out {
                        eprintln!("emo: wait timed out without a matching message");
                    }
                }
            } else {
                let messages = app.read(&request).await?;
                if json {
                    let data = Data::Messages { messages };
                    println!(
                        "{}",
                        serde_json::to_string(&success(operation, data, request_id))?
                    );
                } else {
                    print_messages(&messages, args.ids_only);
                }
            }
            Ok(())
        }
        Command::CancelWait { wait_id } => {
            let app = Application::connect_with_request_id(&paths, operation, request_id).await?;
            let cancelled = app.cancel(&wait_id).await?;
            if json {
                let data = Data::WaitCancelled { wait_id, cancelled };
                println!(
                    "{}",
                    serde_json::to_string(&success(operation, data, request_id))?
                );
            } else if cancelled {
                println!("wait {wait_id} cancelled");
            } else {
                println!("wait {wait_id} is not active");
            }
            Ok(())
        }
        Command::DesktopStatus { connector } => {
            let client = ensure_running(&paths).await?;
            let response = client
                .request(emo_daemon::Command::DesktopStatus { connector })
                .await?;
            let ResponseBody::DesktopStatus { status } = response else {
                return Err(EmoError::Ipc("unexpected desktop status response".into()));
            };
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        Command::DesktopConversations { connector } => {
            let client = ensure_running(&paths).await?;
            let response = client
                .request(emo_daemon::Command::ListDesktopConversations { connector })
                .await?;
            let ResponseBody::DesktopConversations {
                status,
                conversations,
                error,
            } = response
            else {
                return Err(EmoError::Ipc(
                    "unexpected desktop conversations response".into(),
                ));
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
                .request(emo_daemon::Command::ReadDesktopConversation {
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
                return Err(EmoError::Ipc(
                    "unexpected desktop conversation response".into(),
                ));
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
        Command::Audit(args) => match args.command {
            AuditCommand::Isolation(options) => {
                let outcome = emo_audit::execute(AuditOptions {
                    mode: options.mode,
                    source_root: options.source_root,
                    emo_home: cli.home.clone(),
                    trace_dir: options.trace_dir,
                    guard: options.guard,
                    baseline: options.baseline,
                    out: options.out,
                    fail_on_violation: options.fail_on_violation,
                })
                .map_err(|error| EmoError::InvalidInput(error.to_string()))?;
                let rendered = serde_json::to_string_pretty(&outcome.report)?;
                println!("{rendered}");
                if outcome.blocking {
                    return Err(EmoError::InvalidInput("isolation guard failed".into()));
                }
                Ok(())
            }
        },
        Command::Email { command } => match command {
            EmailCommand::Discover { address, json } => {
                let address = read_discovery_address(address)
                    .map_err(|error| EmoError::InvalidInput(error.to_string()))?;
                let result = emo_email_onboarding::discover_email(&address)
                    .map_err(|error| EmoError::InvalidInput(error.to_string()))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!(
                        "local-only discovery for {} (no network, no daemon)",
                        result.address
                    );
                    println!(
                        "verification: static registry only; not live verified; requires user confirmation"
                    );
                    if let Some(profile) = &result.profile {
                        println!(
                            "provider: {} ({:?}); source: {:?}",
                            profile.display_name, result.provider, result.source
                        );
                        for (label, endpoint) in [
                            ("IMAP", profile.incoming.as_ref()),
                            ("SMTP", profile.outgoing.as_ref()),
                        ] {
                            if let Some(endpoint) = endpoint {
                                println!(
                                    "{label}: {}:{} {:?}",
                                    endpoint.host, endpoint.port, endpoint.security
                                );
                            } else {
                                println!("{label}: manual configuration required");
                            }
                        }
                        println!("onboarding: {}", profile.onboarding);
                        if let Some(compatibility) = &result.transport_compatibility {
                            let status = if compatibility.supported {
                                "representable"
                            } else {
                                "unsupported"
                            };
                            println!(
                                "current transport mapping: {status}; no mapping is implemented"
                            );
                            if !compatibility.supported {
                                println!("transport mapping issues: {:?}", compatibility.issues);
                            }
                        }
                        println!("remote autodiscover/SRV/ISPDB: not implemented in this slice");
                    }
                }
                Ok(())
            }
        },
    }
}

fn read_discovery_address(address: Option<String>) -> anyhow::Result<String> {
    match address.as_deref() {
        Some("-") | None => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            // A terminal or pipe normally delivers one trailing line ending.
            // Strip only that delimiter; embedded controls still fail in the
            // address parser and are never echoed.
            let input = input.strip_suffix('\n').unwrap_or(&input);
            let input = input.strip_suffix('\r').unwrap_or(input);
            Ok(input.to_owned())
        }
        Some(address) => Ok(address.to_owned()),
    }
}

/// Read the whole stdin as the message body. The body never reaches argv.
fn read_stdin_text() -> Result<String, EmoError> {
    let max_bytes = emo_core::DEFAULT_MAX_MESSAGE_BYTES;
    let mut buffer = String::new();
    std::io::stdin()
        .take((max_bytes as u64).saturating_add(1))
        .read_to_string(&mut buffer)
        .map_err(EmoError::Io)?;
    if buffer.is_empty() {
        return Err(EmoError::InvalidInput(
            "--text-stdin requires a non-empty body on stdin".into(),
        ));
    }
    if buffer.len() > max_bytes {
        return Err(EmoError::MessageTooLarge {
            size: buffer.len(),
            limit: max_bytes,
        });
    }
    Ok(buffer)
}

fn print_status(data: &Data) {
    let Data::Status(status) = data else {
        return;
    };
    println!("daemon started: {} ms since epoch", status.started_unix_ms);
    println!(
        "  ring: {} messages, {} bytes (memory only)",
        status.ring.messages, status.ring.bytes
    );
    println!("  task facts: {}", status.task_facts);
    println!("  active waiters: {}", status.waiters);
}

fn print_channels(channels: &[emo_core::ChannelInfo]) {
    if channels.is_empty() {
        println!("channels: none configured");
        return;
    }
    println!("channels:");
    for channel in channels {
        println!(
            "  {}: connected={} send_text={} send_file={} download={}",
            channel.id,
            channel.connected,
            channel.can_send_text,
            channel.can_send_file,
            channel.can_download
        );
    }
}

fn print_messages(messages: &[MessageView], ids_only: bool) {
    for message in messages {
        let envelope = &message.envelope;
        if ids_only {
            println!("{}", serde_json::to_string(envelope).unwrap_or_default());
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

async fn setup_command(paths: &EmoPaths, dry_run: bool) -> Result<(), EmoError> {
    let home = dirs::home_dir().ok_or_else(|| {
        EmoError::InvalidInput("could not determine the user home directory".into())
    })?;
    let path_entries = setup::path_entries_from_env();
    let mcp_command = setup::resolve_mcp_command(&path_entries)
        .unwrap_or_else(|| PathBuf::from(format!("emo-mcp{}", std::env::consts::EXE_SUFFIX)));
    let options = setup::SetupOptions::from_env(
        home,
        paths.root.clone(),
        mcp_command,
        setup::resolve_daemon_command(&path_entries),
        path_entries,
        dry_run,
    );
    let mut report =
        setup::plan(&options).map_err(|error| EmoError::Channel(format!("{error:#}")))?;
    if dry_run {
        println!("dry run: no files written; EMO_HOME and the daemon were not probed");
        setup::print_report(&report);
        return Ok(());
    }

    // The daemon owns the exclusive home lock and initializes the
    // task-fact store before Harness config may be written.
    let client = ensure_running(paths).await.map_err(|error| {
        EmoError::Channel(format!(
            "daemon startup failed: {error}. Build the workspace and ensure \
             emo-daemon is on PATH or set EMO_DAEMON_BIN. No Harness config was written."
        ))
    })?;
    setup::verify_mcp_surface(&options.mcp_command, &options.emo_home)
        .await
        .map_err(|error| {
            EmoError::Channel(format!(
                "MCP verification failed: {error}. The emo-mcp binary did not answer \
                 initialize. No Harness config was written."
            ))
        })?;
    setup::apply(&mut report).map_err(|error| EmoError::Channel(format!("{error:#}")))?;
    setup::print_report(&report);
    println!("daemon ready at {}", paths.socket().display());
    print_channel_summary(&client).await;
    Ok(())
}

async fn doctor(paths: &EmoPaths) -> Result<(), EmoError> {
    let client = ensure_running(paths).await?;
    let store =
        FactStore::open(paths.database()).map_err(|error| EmoError::Channel(format!("{error}")))?;
    let columns = store
        .table_columns()
        .map_err(|error| EmoError::Channel(format!("{error}")))?;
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
        return Err(EmoError::Channel(format!(
            "no message persistence: FAIL (forbidden columns: {})",
            bad.iter()
                .map(|name| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let ResponseBody::Status {
        ring, task_facts, ..
    } = client.request(emo_daemon::Command::Status).await?
    else {
        return Err(EmoError::Ipc("unexpected status response".into()));
    };
    let ResponseBody::Channels { channels } =
        client.request(emo_daemon::Command::ListChannels).await?
    else {
        return Err(EmoError::Ipc("unexpected channels response".into()));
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

async fn print_channel_summary(client: &emo_daemon::IpcClient) {
    let Ok(ResponseBody::Channels { channels }) =
        client.request(emo_daemon::Command::ListChannels).await
    else {
        return;
    };
    if channels.is_empty() {
        println!("channels: none configured");
        println!(
            "manual: set EMO_FEISHU_*, EMO_DINGTALK_*, EMO_QQ_*, EMO_DISCORD_BOT_TOKEN, \
             EMO_WECOM_*, EMO_SLACK_APP_TOKEN / EMO_SLACK_BOT_TOKEN, or EMO_TELEGRAM_BOT_TOKEN \
             in the environment that starts emo-daemon, then run `emo-daemon stop` and \
             `emo setup` again"
        );
    } else {
        let ids: Vec<&str> = channels.iter().map(|channel| channel.id.as_str()).collect();
        println!("channels: {}", ids.join(", "));
    }
}

fn token_is_private(path: &std::path::Path) -> Result<bool, EmoError> {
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
