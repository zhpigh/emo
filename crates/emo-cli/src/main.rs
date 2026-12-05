use std::io::{IsTerminal, Read};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use emo_audit::AuditOptions;
use emo_audit::model::AuditMode;
use emo_cli::setup;
use emo_core::{MessageView, OutboundMessage};
use emo_daemon::{Command as DaemonCommand, EmoPaths, IpcClient, ResponseBody, ensure_running};
use emo_store::FactStore;
use zeroize::Zeroizing;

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
    /// List fixture-verified local stdio adapters, or check one adapter id.
    Harness {
        #[command(subcommand)]
        action: HarnessAction,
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
    /// Text for non-email channels only. Email reads the body from stdin.
    #[arg(long, conflicts_with = "file")]
    text: Option<String>,
    #[arg(long)]
    file: Option<PathBuf>,
    #[arg(long)]
    reply_to: Option<String>,
    /// Email-only JSON request passed to the daemon's prepare/send path.
    #[arg(long = "email-json")]
    email_json: Option<String>,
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
            let mut report = setup::plan(&options)?;
            if dry_run {
                println!("dry run: no files written; EMO_HOME and the daemon were not probed");
                setup::print_report(&report);
                return Ok(());
            }

            // The daemon owns the exclusive home lock and initializes the
            // task-fact store before Harness config may be written.
            let client = ensure_running(&paths).await.map_err(|_| {
                anyhow::anyhow!(
                    "daemon startup failed. Build the workspace and ensure \
                     emo-daemon is on PATH or set EMO_DAEMON_BIN. No Harness config was written."
                )
            })?;
            setup::verify_mcp_surface(&options.mcp_command, &options.emo_home)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "MCP verification failed: {error:#}. The emo-mcp binary failed the \
                         initialize/tools-list contract. No Harness config was written."
                    )
                })?;
            setup::apply(&mut report)?;
            setup::print_report(&report);
            println!("daemon ready (local Unix socket)");
            print_channel_summary(&client).await?;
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
                        anyhow::anyhow!("unsupported Harness adapter; see `emo harness list`")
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
            let text = args.text.map(Zeroizing::new);
            if args.channel == "email" && text.is_some() {
                anyhow::bail!("email does not accept --text; provide the body on stdin");
            }
            let mut email = parse_cli_email_request(&args.channel, args.email_json.as_deref())?;
            let (body, file_name) = match args.file {
                Some(path) => {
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
                    (outbound.body, Some(file_name))
                }
                None if args.channel == "email" => (read_email_body()?, None),
                None => {
                    let text = text.ok_or_else(|| anyhow::anyhow!("provide --text or --file"))?;
                    (emo_core::SecretBytes::from_zeroizing_text(text), None)
                }
            };
            let client = ensure_running(&paths).await?;
            let body_base64 = body.to_base64_zeroizing();
            let mut conversation_id = args.conversation_id;
            if args.channel == "email" {
                let request = email
                    .as_mut()
                    .expect("email channel requires a parsed email request");
                if request
                    .get("draft")
                    .and_then(serde_json::Value::as_str)
                    .is_none()
                {
                    if let Some(reply_to) = &args.reply_to
                        && request.get("thread").is_none()
                    {
                        request["thread"] = serde_json::json!(reply_to);
                    }
                    let response = client
                        .request(DaemonCommand::PrepareEmail {
                            email: email.clone().expect("email request"),
                            body_base64,
                            file_name,
                        })
                        .await?;
                    let ResponseBody::EmailPrepared { prepared } = response else {
                        anyhow::bail!("unexpected email preparation response");
                    };
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "prepared": prepared,
                            "next": "Review the intent, then rerun with --email-json containing the returned draft. Delivery is limited by the owner's configured recipient allowlist; this is not per-message human approval."
                        }))?
                    );
                    return Ok(());
                }
                let draft = request
                    .get("draft")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("email draft is missing"))?;
                conversation_id = draft.to_owned();
                email = Some(serde_json::json!({ "draft": draft }));
            }
            let response = client
                .request(DaemonCommand::SendMessage {
                    channel: args.channel,
                    conversation_id,
                    body_base64,
                    file_name,
                    reply_to: args.reply_to,
                    email,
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
                })?;
                let rendered = serde_json::to_string_pretty(&outcome.report)
                    .map_err(|_| anyhow::anyhow!("could not serialize audit report"))?;
                println!("{rendered}");
                if outcome.blocking {
                    anyhow::bail!("isolation guard failed");
                }
                Ok(())
            }
        },
        Command::Email { command } => match command {
            EmailCommand::Discover { address, json } => {
                let address = read_discovery_address(address)?;
                let result = emo_email_onboarding::discover_email(&address)
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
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

fn read_email_body() -> anyhow::Result<emo_core::SecretBytes> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprintln!("Enter message body on stdin, then press Ctrl-D:");
    }
    // Read directly into wiping storage, without a reallocating Vec or the
    // standard library's shared, non-wiping Stdin buffer.
    let limit = emo_core::DEFAULT_MAX_MESSAGE_BYTES;
    let mut bytes = Zeroizing::new(vec![0; limit + 1]);
    let mut input = std::fs::File::from(stdin.as_fd().try_clone_to_owned()?);
    let mut used = 0;
    while used < bytes.len() {
        match input.read(&mut bytes[used..]) {
            Ok(0) => break,
            Ok(count) => used += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::ensure!(
        used <= limit,
        "email body from stdin exceeds the size limit"
    );
    anyhow::ensure!(used != 0, "message body from stdin is empty");
    anyhow::ensure!(
        std::str::from_utf8(&bytes[..used]).is_ok(),
        "email body from stdin is not UTF-8"
    );
    bytes.truncate(used);
    Ok(emo_core::SecretBytes::from_zeroizing(bytes))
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

fn parse_cli_email_request(
    channel: &str,
    raw: Option<&str>,
) -> anyhow::Result<Option<serde_json::Value>> {
    match (channel, raw) {
        ("email", Some(raw)) => {
            let request = serde_json::from_str::<serde_json::Value>(raw)?;
            if !request.is_object() {
                anyhow::bail!("--email-json must contain a JSON object");
            }
            Ok(Some(request))
        }
        ("email", None) => {
            anyhow::bail!("--email-json is required for the email channel")
        }
        (_, Some(_)) => {
            anyhow::bail!("--email-json is only valid for the email channel")
        }
        (_, None) => Ok(None),
    }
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
            "manual: set EMO_FEISHU_*, EMO_DINGTALK_*, EMO_QQ_*, EMO_DISCORD_BOT_TOKEN, \
             EMO_WECOM_*, EMO_SLACK_APP_TOKEN / EMO_SLACK_BOT_TOKEN, or EMO_TELEGRAM_BOT_TOKEN \
             in the environment that starts emo-daemon, then run `emo-daemon stop` and \
             `emo setup` again"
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

#[cfg(test)]
mod tests {
    use super::parse_cli_email_request;
    use serde_json::json;

    #[test]
    fn cli_email_request_is_required_and_forwarded() {
        let request = parse_cli_email_request(
            "email",
            Some(r#"{"from":"owner@example.test","to":["friend@example.test"]}"#),
        )
        .unwrap()
        .unwrap();
        assert_eq!(request["from"], "owner@example.test");
        assert_eq!(request["to"], json!(["friend@example.test"]));
        assert!(parse_cli_email_request("email", None).is_err());
        assert!(parse_cli_email_request("feishu", Some("{}")).is_err());
        assert!(parse_cli_email_request("feishu", None).unwrap().is_none());
    }

    #[test]
    fn cli_email_json_must_be_an_object() {
        assert!(parse_cli_email_request("email", Some("[]")).is_err());
        assert!(parse_cli_email_request("email", Some("not-json")).is_err());
    }
}
