use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::{Args, Parser, Subcommand};
use emo_audit::AuditOptions;
use emo_audit::model::AuditMode;
use emo_cli::setup;
use emo_core::{MessageView, OutboundMessage};
use emo_daemon::{Command as DaemonCommand, EmoPaths, IpcClient, ResponseBody, ensure_running};
use emo_store::FactStore;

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
        /// Proceed after reviewing known project-layer emo MCP overrides;
        /// setup still never rewrites or deletes those project settings.
        #[arg(long)]
        acknowledge_project_overrides: bool,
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
    /// Report webhook connection readiness and effective capabilities as JSON.
    Connections(ConnectionArgs),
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
    /// Audit local state; --offline never starts a daemon or accesses the network.
    Doctor {
        #[arg(long)]
        offline: bool,
        #[arg(long, requires = "offline")]
        json: bool,
        /// Limit offline diagnostics to an implemented channel (repeatable).
        #[arg(long, value_name = "CHANNEL", requires = "offline")]
        channel: Vec<String>,
    },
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
    #[arg(long, conflicts_with = "file")]
    text: Option<String>,
    #[arg(long, conflicts_with = "text")]
    file: Option<PathBuf>,
    #[arg(long)]
    reply_to: Option<String>,
}

#[derive(Debug, Args)]
struct ConnectionArgs {
    #[arg(long)]
    connection: Option<String>,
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
        Ok(code) => code,
        Err(error) => {
            eprintln!("emo: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    let paths = cli
        .home
        .clone()
        .map_or_else(EmoPaths::discover, EmoPaths::from_home);
    match cli.command {
        Command::Setup {
            dry_run,
            acknowledge_project_overrides,
        } => {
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
                acknowledge_project_overrides,
            )?;
            let mut report = setup::plan(&options)?;
            if dry_run {
                println!("dry run: no files written; EMO_HOME and the daemon were not probed");
                setup::print_report(&report);
                return Ok(ExitCode::SUCCESS);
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
            Ok(ExitCode::SUCCESS)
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
                        "{}: local stdio, user scope\ndefault: ~/{}\nofficial docs: {}\nadapter version: {}\napi/protocol: {}/{}\ncore compatibility: {}..={}\ncapabilities: {}\nverification: {}",
                        a.label,
                        a.default_file(),
                        a.docs_url,
                        a.adapter_version,
                        a.api_version,
                        a.protocol_version,
                        a.core_min_version,
                        a.core_max_version,
                        a.capabilities.join(", "),
                        a.verification
                    );
                    if let Some(name) = a.location_override {
                        println!("location override: {name}");
                    }
                    match a.format {
                        emo_harness::Format::AmpJson => println!(
                            "configuration: existing strict-JSON file required; JSONC is unsupported and fails closed"
                        ),
                        emo_harness::Format::OpenCodeJson => println!(
                            "configuration: default detection requires an existing strict-JSON file; EMO_OPENCODE_CONFIG_DIR may create opencode.json in an empty override directory; JSONC is unsupported and fails closed"
                        ),
                        emo_harness::Format::ContinueYaml => println!(
                            "configuration: existing YAML with name, version and schema: v1 required; comments are preserved; EMO_CONTINUE_CONFIG_PATH is an exact file override"
                        ),
                        emo_harness::Format::ZedJson => println!(
                            "configuration: strict JSON only; JSONC is unsupported and fails closed; EMO_ZED_SETTINGS_PATH is an exact file override and is required for nonstandard Linux XDG_CONFIG_HOME locations"
                        ),
                        emo_harness::Format::DevinJson => println!(
                            "configuration: current Local 3.6 / v3000.3 path; strict JSON only; EMO_DEVIN_MCP_PATH is an exact file override"
                        ),
                        emo_harness::Format::RooJson => println!(
                            "configuration: existing editor-globalStorage-specific file required; use EMO_ROO_MCP_SETTINGS_PATH for custom storage; strict JSON only"
                        ),
                        emo_harness::Format::PiJson => println!(
                            "configuration: user-scope mcpServers stdio entry; strict JSON only; EMO_PI_MCP_PATH is an exact file override; any project .pi/mcp.json mcpServers.emo entry at the current workspace root, including enabled=false, may override or disable the user-scope server and requires --acknowledge-project-overrides without being modified"
                        ),
                        emo_harness::Format::T3CodeJson => println!(
                            "configuration: user mcpServers flattened command/args/env entry; strict JSON only; EMO_T3_CODE_SETTINGS_PATH is an exact file override; any projectSettingsOverrides emo entry in the effective settings file requires --acknowledge-project-overrides because T3 project-id derivation is not available"
                        ),
                        emo_harness::Format::GptmeToml => println!(
                            "configuration: comment-preserving [[mcp.servers]] TOML; missing MCP enablement is added, explicit disablement is not changed; sibling runtime/local overlays abort at plan and apply; workspace/.github gptme.toml and sibling gptme.local.toml emo overrides or MCP disablement require --acknowledge-project-overrides and are never modified; absolute XDG_CONFIG_HOME is honored only with gptme installation evidence; EMO_GPTME_CONFIG_PATH is an exact file override"
                        ),
                        emo_harness::Format::GooseYaml => println!(
                            "configuration: existing shared YAML required; comment-preserving extensions.emo stdio entry; aliases, tags and merge keys are rejected; etcetera 0.11 uses XDG on macOS and Linux, so absolute XDG_CONFIG_HOME selects goose/config.yaml and absolute GOOSE_PATH_ROOT selects config/config.yaml; EMO_GOOSE_CONFIG_PATH is an exact file override"
                        ),
                        _ => {}
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
                    return Ok(ExitCode::SUCCESS);
                }
                if !args.wait
                    || (args.timeout > 0 && start.elapsed() >= Duration::from_secs(args.timeout))
                {
                    return Ok(ExitCode::SUCCESS);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        Command::Connections(args) => {
            let client = ensure_running(&paths).await?;
            let response = match args.connection {
                Some(connection_id) => {
                    client
                        .request(DaemonCommand::ConnectionStatus { connection_id })
                        .await?
                }
                None => client.request(DaemonCommand::ListConnections).await?,
            };
            let value = match response {
                ResponseBody::Connections { connections } => serde_json::json!({
                    "connections": connections
                }),
                ResponseBody::Connection { connection } => serde_json::json!({
                    "connection": connection
                }),
                _ => anyhow::bail!("unexpected connection status response"),
            };
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor {
            offline,
            json,
            channel,
        } => {
            if offline {
                return doctor_offline(&paths.root, json, &channel);
            }
            for id in &channel {
                anyhow::ensure!(
                    emo_onboarding::channel(id).is_some(),
                    "unknown channel `{id}`; implemented channels: {}",
                    emo_onboarding::channel_ids().join(", ")
                );
            }
            doctor(&paths).await?;
            Ok(ExitCode::SUCCESS)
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
                Ok(ExitCode::SUCCESS)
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
                Ok(ExitCode::SUCCESS)
            }
        },
    }
}

fn read_discovery_address(address: Option<String>) -> anyhow::Result<String> {
    if let Some(address) = address.filter(|address| address != "-") {
        return Ok(address);
    }

    let stdin = std::io::stdin().lock();
    // A producer that opens the pipe and stalls must not own CLI liveness.
    read_discovery_address_from(&stdin, Duration::from_secs(5))
}

fn read_discovery_address_from(stdin: &impl AsFd, timeout: Duration) -> anyhow::Result<String> {
    // RFC 5321's SMTP path limit is 256 octets including the angle brackets.
    // Leave room for CRLF separately; this is a stdin bound, not validation.
    const MAX_ADDRESS_BYTES: usize = 254;
    let deadline = Instant::now() + timeout;
    read_stdin_line(stdin, MAX_ADDRESS_BYTES, deadline)
}

fn read_stdin_line(
    stdin: &impl AsFd,
    max_address_bytes: usize,
    deadline: Instant,
) -> anyhow::Result<String> {
    use rustix::io::{Errno, read};

    const MAX_STDIN_BYTES: usize = 256;
    let mut input = [0; MAX_STDIN_BYTES];
    let mut filled = 0;
    let line = loop {
        anyhow::ensure!(
            Instant::now() < deadline,
            "timed out waiting for one email address line on stdin"
        );
        anyhow::ensure!(
            filled <= max_address_bytes
                || (filled == max_address_bytes + 1 && input[filled - 1] == b'\r'),
            "email address exceeds the stdin limit of {max_address_bytes} bytes"
        );
        // Poll instead of setting O_NONBLOCK on stdin. File status flags are
        // shared with the caller's inherited descriptor, and default signal
        // termination bypasses any restoration that a destructor could perform.
        wait_until_readable(stdin, deadline)?;
        let count = match read(stdin, &mut input[filled..]) {
            Ok(count) => count,
            Err(Errno::AGAIN) => continue,
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        };
        if count == 0 {
            break &input[..filled];
        }
        let end = filled + count;
        if let Some(newline) = input[filled..end].iter().position(|&byte| byte == b'\n') {
            let newline = filled + newline;
            anyhow::ensure!(
                newline + 1 == end,
                "invalid email address: extra stdin data"
            );
            // Drain bytes queued before or during this read, including bytes
            // beyond the fixed buffer. For blocking stdin, a zero-time poll is
            // the EAGAIN boundary; bytes delivered only afterward are outside
            // this one-line contract.
            let mut extra = [0; 1];
            loop {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "timed out draining trailing stdin data"
                );
                if !poll_readable(stdin, Duration::ZERO)? {
                    break;
                }
                match read(stdin, &mut extra) {
                    Ok(0) | Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => continue,
                    Ok(_) => anyhow::bail!("invalid email address: extra stdin data"),
                    Err(error) => return Err(error.into()),
                }
            }
            let line = &input[..newline];
            break line.strip_suffix(b"\r").unwrap_or(line);
        }
        filled = end;
    };
    anyhow::ensure!(
        line.len() <= max_address_bytes,
        "email address exceeds the stdin limit of {max_address_bytes} bytes"
    );
    Ok(std::str::from_utf8(line)
        .map_err(|_| anyhow::anyhow!("invalid email address: stdin is not UTF-8"))?
        .to_owned())
}

fn wait_until_readable(stdin: &impl AsFd, deadline: Instant) -> anyhow::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(
            !remaining.is_zero(),
            "timed out waiting for one email address line on stdin"
        );
        if poll_readable(stdin, remaining)? {
            return Ok(());
        }
    }
}

fn poll_readable(stdin: &impl AsFd, timeout: Duration) -> anyhow::Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;

    let timeout =
        Timespec::try_from(timeout).map_err(|_| anyhow::anyhow!("invalid stdin timeout"))?;
    let immediate = timeout == Timespec::default();
    loop {
        let mut fds = [PollFd::new(stdin, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Ok(false),
            Ok(_) => return Ok(true),
            // A zero-time drain can retry without extending any deadline. For
            // a timed wait, let the caller recompute the remaining duration.
            Err(Errno::INTR) if immediate => continue,
            Err(Errno::INTR) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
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

fn doctor_offline(
    root: &std::path::Path,
    json: bool,
    selected: &[String],
) -> anyhow::Result<ExitCode> {
    let report = emo_onboarding::doctor_offline(root, &emo_onboarding::SystemEnvironment, selected);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("emo doctor — offline local audit (no daemon, network, or secret values)");
        for check in &report.checks {
            println!(
                "{:?} {}: {}",
                check.status,
                check.id,
                check.evidence.join("; ")
            );
            if let Some(reason) = &check.reason {
                println!(
                    "  reason: {}; remediation: {}",
                    reason.code, reason.remediation
                );
            }
        }
        for channel in &report.channels {
            let status = if !channel.implemented
                || channel.configured == emo_onboarding::ConfiguredState::Invalid
            {
                emo_onboarding::CheckStatus::Fail
            } else if channel.enabled {
                emo_onboarding::CheckStatus::Pass
            } else {
                emo_onboarding::CheckStatus::Skipped
            };
            println!(
                "{status:?} {}: implemented={} enabled={} configured={:?} authorized={}",
                channel.id,
                channel.implemented,
                channel.enabled,
                channel.configured,
                channel.authorized,
            );
            for reason in &channel.reasons {
                println!(
                    "  reason: {}; fields: {}; remediation: {}",
                    reason.code,
                    reason.fields.join(", "),
                    reason.remediation,
                );
            }
        }
        println!("exit code: {}", report.exit_code);
    }
    Ok(ExitCode::from(report.exit_code))
}

async fn doctor(paths: &EmoPaths) -> anyhow::Result<()> {
    let client = ensure_running(paths).await?;
    // Include the running daemon's WAL here. The offline path instead opens
    // an immutable snapshot and skips when a pending WAL is present.
    let store = FactStore::open_existing(paths.database())?;
    let schema = emo_onboarding::audit_store_schema(&store);
    anyhow::ensure!(
        schema.status == emo_onboarding::CheckStatus::Pass,
        "no message persistence: FAIL ({})",
        schema
            .reason
            .map_or("schema_unreadable", |reason| reason.code),
    );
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
        emo_store::TASK_FACT_COLUMNS.len()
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
            "implemented channels: {}",
            emo_onboarding::channel_ids().join(", ")
        );
        println!("manual channel configuration (names only, never values):");
        for line in emo_onboarding::credential_guide().lines() {
            println!("  {line}");
        }
        println!(
            "set credentials in the environment that starts emo-daemon, then run \
             `emo-daemon stop` and `emo setup` again"
        );
    } else {
        let ids: Vec<&str> = channels.iter().map(|channel| channel.id.as_str()).collect();
        println!("channels: {}", ids.join(", "));
        let missing: Vec<&str> = emo_onboarding::CHANNELS
            .iter()
            .filter(|descriptor| !ids.contains(&descriptor.id))
            .map(|descriptor| descriptor.id)
            .collect();
        if !missing.is_empty() {
            println!("implemented but not configured: {}", missing.join(", "));
        }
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
    use super::read_discovery_address_from;
    use std::cell::Cell;
    use std::io::Write;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use rustix::fs::fcntl_getfl;
    use rustix::process::{Pid, Signal, kill_process};

    const SIGNAL_PROBE_ENV: &str = "EMO_TEST_DISCOVERY_SIGNAL_PROBE";
    const SIGNAL_PROBE_SIGNAL_ENV: &str = "EMO_TEST_DISCOVERY_SIGNAL_PROBE_SIGNAL";

    struct PanicOnThirdAccess<'a> {
        fd: &'a UnixStream,
        accesses: Cell<usize>,
    }

    impl AsFd for PanicOnThirdAccess<'_> {
        fn as_fd(&self) -> BorrowedFd<'_> {
            let accesses = self.accesses.get() + 1;
            self.accesses.set(accesses);
            assert_ne!(accesses, 3, "injected panic after stdin access");
            self.fd.as_fd()
        }
    }

    struct SignalOnFirstAccess {
        stdin: std::io::Stdin,
        signal: Signal,
        started: Cell<bool>,
    }

    impl AsFd for SignalOnFirstAccess {
        fn as_fd(&self) -> BorrowedFd<'_> {
            if !self.started.replace(true) {
                let signal = self.signal;
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(100));
                    let pid = Pid::from_raw(
                        i32::try_from(std::process::id()).expect("process id fits in pid_t"),
                    )
                    .expect("nonzero process id");
                    let _ = kill_process(pid, signal);
                });
            }
            self.stdin.as_fd()
        }
    }

    #[test]
    fn discovery_results_leave_stdin_flags_unchanged() {
        for (input, succeeds) in [
            (b"alice@example.com\n".as_slice(), true),
            (b"alice@example.com".as_slice(), true),
            (b"alice@example.com\nextra\n".as_slice(), false),
        ] {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(input).unwrap();
            drop(writer);
            let original_flags = fcntl_getfl(&reader).unwrap();

            let result = read_discovery_address_from(&reader, Duration::from_secs(1));

            assert_eq!(result.is_ok(), succeeds, "{result:?}");
            assert_eq!(fcntl_getfl(&reader).unwrap(), original_flags);
        }
    }

    #[test]
    fn discovery_timeout_leaves_stdin_flags_unchanged() {
        let (reader, _writer) = UnixStream::pair().unwrap();
        let original_flags = fcntl_getfl(&reader).unwrap();

        let result = read_discovery_address_from(&reader, Duration::from_millis(25));

        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("timed out waiting for one email address line")
        );
        assert_eq!(fcntl_getfl(&reader).unwrap(), original_flags);
    }

    #[test]
    fn discovery_panic_leaves_stdin_flags_unchanged() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"alice@example.com\n").unwrap();
        let original_flags = fcntl_getfl(&reader).unwrap();
        let stdin = PanicOnThirdAccess {
            fd: &reader,
            accesses: Cell::new(0),
        };

        let result = catch_unwind(AssertUnwindSafe(|| {
            read_discovery_address_from(&stdin, Duration::from_secs(1))
        }));

        assert!(result.is_err(), "the injected stdin panic did not fire");
        assert_eq!(fcntl_getfl(&reader).unwrap(), original_flags);
    }

    #[test]
    fn discovery_signal_leaves_inherited_stdin_flags_unchanged() {
        for (name, signal) in [("INT", Signal::INT), ("TERM", Signal::TERM)] {
            let (reader, writer) = UnixStream::pair().unwrap();
            let inherited = reader.try_clone().unwrap();
            let original_flags = fcntl_getfl(&inherited).unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("tests::discovery_signal_probe_child")
                .arg("--nocapture")
                .env(SIGNAL_PROBE_ENV, "1")
                .env(SIGNAL_PROBE_SIGNAL_ENV, name)
                .stdin(Stdio::from(OwnedFd::from(reader)))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn discovery signal probe");
            let deadline = Instant::now() + Duration::from_secs(5);
            while child
                .try_wait()
                .expect("check discovery signal probe")
                .is_none()
            {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    child.wait().expect("reap discovery signal probe");
                    panic!("discovery signal probe did not terminate");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let output = child
                .wait_with_output()
                .expect("collect signal probe output");
            drop(writer);

            assert_eq!(fcntl_getfl(&inherited).unwrap(), original_flags);
            assert_eq!(
                output.status.signal(),
                Some(signal.as_raw()),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn discovery_signal_probe_child() {
        if std::env::var_os(SIGNAL_PROBE_ENV).is_none() {
            return;
        }
        let signal = match std::env::var(SIGNAL_PROBE_SIGNAL_ENV).as_deref() {
            Ok("INT") => Signal::INT,
            Ok("TERM") => Signal::TERM,
            _ => panic!("unknown discovery signal probe signal"),
        };
        let stdin = SignalOnFirstAccess {
            stdin: std::io::stdin(),
            signal,
            started: Cell::new(false),
        };

        let result = read_discovery_address_from(&stdin, Duration::from_secs(2));

        panic!("discovery signal probe returned before termination: {result:?}");
    }
}
