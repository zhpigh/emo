use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::{Args, Parser, Subcommand};
use emo_audit::AuditOptions;
use emo_audit::model::AuditMode;
use emo_cli::setup;
use emo_core::{MessageView, OutboundMessage};
use emo_daemon::confirmation::{confirmation_key_from_env, line_send_confirmation_proof};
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
    /// Approve and execute one exact pending LINE push after reviewing its content.
    ApproveLineSend(ApproveLineSendArgs),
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
struct ApproveLineSendArgs {
    operation_id: String,
    /// Confirm without a prompt only when this command is explicitly run by the owner.
    #[arg(long)]
    yes: bool,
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
            if args.channel == "line" {
                anyhow::ensure!(args.file.is_none(), "LINE supports text sends only");
                anyhow::ensure!(
                    args.reply_to.is_none(),
                    "LINE reply is unavailable until an owner-approved inbound path exists"
                );
            }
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
            let outgoing = outgoing_send_command(
                args.channel,
                args.conversation_id,
                body_base64,
                file_name,
                args.reply_to,
            )?;
            match outgoing {
                command @ DaemonCommand::PrepareLineSend { .. } => {
                    let response = client.request(command).await?;
                    let ResponseBody::LineSendPrepared { prepared } = response else {
                        anyhow::bail!("unexpected LINE preparation response");
                    };
                    if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
                        confirm_line_send_interactively(&client, prepared).await?;
                    } else {
                        // Non-interactive callers receive metadata only. The
                        // owner retrieves the exact body in a visible terminal.
                        println!("{}", serde_json::to_string_pretty(&prepared)?);
                        eprintln!(
                            "LINE send prepared; run `emo approve-line-send {}` from a terminal where both stdin and stderr are visible before it expires.",
                            prepared.operation_id
                        );
                    }
                }
                command @ DaemonCommand::SendMessage { .. } => {
                    let response = client.request(command).await?;
                    match response {
                        ResponseBody::Sent { sent } => {
                            println!("{}", serde_json::to_string_pretty(&sent)?)
                        }
                        _ => anyhow::bail!("unexpected send response"),
                    }
                }
                _ => anyhow::bail!("unexpected outgoing command"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::ApproveLineSend(args) => {
            require_visible_owner_surface(
                std::io::stdin().is_terminal(),
                std::io::stderr().is_terminal(),
            )?;
            let client = ensure_running(&paths).await?;
            let response = client
                .request(DaemonCommand::GetLineSendPending {
                    operation_id: args.operation_id.clone(),
                })
                .await?;
            let ResponseBody::LineSendPending { pending } = response else {
                anyhow::bail!("unexpected LINE pending-operation response");
            };
            if args.yes {
                print_pending_line_send(&pending)?;
                eprintln!("Explicit --yes approval was supplied for this exact LINE operation.");
            } else {
                prompt_for_line_send_approval(&pending)?;
            }
            execute_confirmed_line_send(&client, &pending).await?;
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

fn outgoing_send_command(
    channel: String,
    conversation_id: String,
    body_base64: String,
    file_name: Option<String>,
    reply_to: Option<String>,
) -> anyhow::Result<DaemonCommand> {
    if channel == "line" {
        anyhow::ensure!(file_name.is_none(), "LINE supports text sends only");
        anyhow::ensure!(
            reply_to.is_none(),
            "LINE reply is unavailable until an owner-approved inbound path exists"
        );
        Ok(DaemonCommand::PrepareLineSend {
            conversation_id,
            body_base64,
        })
    } else {
        Ok(DaemonCommand::SendMessage {
            channel,
            conversation_id,
            body_base64,
            file_name,
            reply_to,
        })
    }
}

fn require_visible_owner_surface(
    stdin_terminal: bool,
    stderr_terminal: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        stdin_terminal && stderr_terminal,
        "LINE owner confirmation requires both stdin and stderr to be visible interactive terminals; redirecting either stream disables approval"
    );
    Ok(())
}

async fn confirm_line_send_interactively(
    client: &IpcClient,
    prepared: emo_daemon::confirmation::LineSendPrepared,
) -> anyhow::Result<()> {
    require_visible_owner_surface(
        std::io::stdin().is_terminal(),
        std::io::stderr().is_terminal(),
    )?;
    let response = client
        .request(DaemonCommand::GetLineSendPending {
            operation_id: prepared.operation_id.clone(),
        })
        .await?;
    let ResponseBody::LineSendPending { pending } = response else {
        anyhow::bail!("unexpected LINE pending-operation response");
    };
    anyhow::ensure!(
        pending.operation_id == prepared.operation_id
            && pending.channel == prepared.channel
            && pending.conversation_id == prepared.conversation_id
            && pending.content_sha256 == prepared.content_sha256,
        "pending LINE operation metadata changed during approval"
    );
    print_pending_line_send(&pending)?;
    prompt_for_line_send_approval(&pending)?;
    execute_confirmed_line_send(client, &pending).await
}

fn print_pending_line_send(
    pending: &emo_daemon::confirmation::LineSendPending,
) -> anyhow::Result<()> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&pending.body_base64)
        .map_err(|_| anyhow::anyhow!("pending LINE body is invalid"))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow::anyhow!("pending LINE body is not UTF-8"))?;
    eprintln!("LINE channel: {}", line_preview_text(&pending.channel));
    eprintln!(
        "LINE destination: {}",
        line_preview_text(&pending.conversation_id)
    );
    eprintln!("LINE content SHA-256: {}", pending.content_sha256);
    eprintln!("LINE expires at (unix ms): {}", pending.expires_at_unix_ms);
    eprintln!("--- exact LINE content (controls, bidi, and backslashes escaped) ---");
    eprintln!("{}", line_preview_text(text));
    eprintln!("--- end LINE content ---");
    Ok(())
}

fn prompt_for_line_send_approval(
    pending: &emo_daemon::confirmation::LineSendPending,
) -> anyhow::Result<()> {
    require_visible_owner_surface(
        std::io::stdin().is_terminal(),
        std::io::stderr().is_terminal(),
    )?;
    eprint!(
        "Approve this exact LINE operation {}? [y/N] ",
        line_preview_text(&pending.operation_id)
    );
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    anyhow::ensure!(
        matches!(answer.trim(), "y" | "Y" | "yes" | "YES"),
        "LINE operation was not confirmed"
    );
    Ok(())
}

async fn execute_confirmed_line_send(
    client: &IpcClient,
    pending: &emo_daemon::confirmation::LineSendPending,
) -> anyhow::Result<()> {
    let key = confirmation_key_from_env()?.ok_or_else(|| {
        anyhow::anyhow!("EMO_LINE_SEND_CONFIRMATION_KEY is required in the owner terminal")
    })?;
    let proof = line_send_confirmation_proof(
        key.as_bytes(),
        &pending.operation_id,
        &pending.operation_digest,
    )?;
    let response = client
        .request(DaemonCommand::ConfirmLineSend {
            operation_id: pending.operation_id.clone(),
            owner_confirmation: proof,
        })
        .await?;
    match response {
        ResponseBody::Sent { sent } => println!("{}", serde_json::to_string_pretty(&sent)?),
        _ => anyhow::bail!("unexpected LINE confirmation response"),
    }
    Ok(())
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

/// Render the owner approval preview without terminal control sequences or
/// invisible Unicode 16.0 `Cf` format characters. The ranges below also include
/// U+206A..=U+206F, a reserved deprecated formatting range. Backslashes are
/// escaped too, so a literal `\n` spelling is distinct from an actual newline
/// rendered as `\n`.
fn line_preview_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        if character == '\\'
            || character.is_control()
            || matches!(character, '\u{2028}' | '\u{2029}')
            || is_unicode_format_control(character)
        {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
    output
}

fn is_unicode_format_control(character: char) -> bool {
    matches!(
        character as u32,
        0x00ad
            | 0x061c
            | 0x06dd
            | 0x070f
            | 0x08e2
            | 0x180e
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0x110bd
            | 0x110cd
            | 0x1bca0..=0x1bca3
            | 0x1d173..=0x1d17a
            | 0xe0001
            | 0xe0020..=0xe007f
    ) || ('\u{0600}'..='\u{0605}').contains(&character)
        || ('\u{0890}'..='\u{0891}').contains(&character)
        || ('\u{13430}'..='\u{1343f}').contains(&character)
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
        println!(
            "emo doctor — offline local audit (no daemon or network; secret values are never printed)"
        );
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
    use super::*;

    #[test]
    fn line_send_always_prepares_and_never_selects_direct_send() {
        let command = outgoing_send_command(
            "line".into(),
            "user:U123".into(),
            BASE64.encode(b"exact text"),
            None,
            None,
        )
        .unwrap();
        assert!(matches!(command, DaemonCommand::PrepareLineSend { .. }));

        assert!(
            outgoing_send_command(
                "line".into(),
                "user:U123".into(),
                BASE64.encode(b"x"),
                Some("file.txt".into()),
                None
            )
            .is_err()
        );
        assert!(
            outgoing_send_command(
                "line".into(),
                "user:U123".into(),
                BASE64.encode(b"x"),
                None,
                Some("message-id".into())
            )
            .is_err()
        );
    }

    #[test]
    fn owner_approval_requires_both_streams_to_be_visible_terminals() {
        assert!(require_visible_owner_surface(true, true).is_ok());
        assert!(require_visible_owner_surface(false, true).is_err());
        assert!(require_visible_owner_surface(true, false).is_err());
        assert!(require_visible_owner_surface(false, false).is_err());
    }

    #[test]
    fn line_preview_distinguishes_literal_escapes_controls_and_bidi() {
        let input = concat!(
            r"literal \n",
            "\n",
            "\t",
            "\r",
            "\u{202e}",
            "\u{2066}",
            "\u{2028}",
            "\\",
        );
        let expected = concat!(
            r"literal \\n",
            r"\n",
            r"\t",
            r"\r",
            r"\u{202e}",
            r"\u{2066}",
            r"\u{2028}",
            r"\\",
        );
        assert_eq!(line_preview_text(input), expected);
        assert!(!line_preview_text(input).contains('\u{202e}'));
        assert!(!line_preview_text(input).contains('\n'));
    }

    #[test]
    fn line_preview_neutralizes_the_full_bidi_control_set() {
        let controls: Vec<char> = ['\u{061c}', '\u{200e}', '\u{200f}']
            .into_iter()
            .chain('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{206f}')
            .collect();
        for control in controls {
            let rendered = line_preview_text(&control.to_string());
            assert_eq!(rendered, control.escape_default().to_string());
            assert!(!rendered.contains(control));
        }
    }

    #[test]
    fn line_preview_escapes_format_controls_and_preserves_ordinary_unicode() {
        let controls = [
            '\u{0600}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{2060}',
            '\u{feff}',
            '\u{13430}',
            '\u{e007f}',
        ];
        for control in controls {
            let rendered = line_preview_text(&control.to_string());
            assert_eq!(rendered, control.escape_default().to_string());
            assert!(!rendered.contains(control));
        }
        assert_eq!(line_preview_text("你好 café Ω 🙂"), "你好 café Ω 🙂");
    }

    #[test]
    fn line_preparation_is_metadata_only() {
        let prepared = emo_daemon::confirmation::LineSendPrepared {
            operation_id: "fixture-operation".into(),
            channel: "line".into(),
            conversation_id: "user:U123".into(),
            content_sha256: "fixture-digest".into(),
            expires_at_unix_ms: 123,
        };
        let value = serde_json::to_value(prepared).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(
            object
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            [
                "channel",
                "content_sha256",
                "conversation_id",
                "expires_at_unix_ms",
                "operation_id",
            ]
            .into_iter()
            .collect()
        );
        assert!(
            object
                .values()
                .all(|value| !value.as_str().is_some_and(|text| text.contains("body")))
        );
    }

    #[test]
    fn non_line_send_keeps_direct_send_path() {
        let command = outgoing_send_command(
            "feishu".into(),
            "chat:123".into(),
            BASE64.encode(b"exact text"),
            Some("file.txt".into()),
            Some("message-id".into()),
        )
        .unwrap();
        assert!(matches!(command, DaemonCommand::SendMessage { .. }));
    }
}
