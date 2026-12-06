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
use zeroize::{Zeroize, Zeroizing};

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
    /// Review one prepared external send; approval fails closed until an
    /// owner-provenance broker is configured.
    Approve {
        /// Must be `-`; the opaque handle is read from the first stdin line so
        /// it never needs to appear in process listings.
        #[arg(long)]
        draft: String,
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
    conversation_id: Option<String>,
    /// Text for non-email channels only. Email reads the body from stdin.
    #[arg(long, conflicts_with = "file")]
    text: Option<String>,
    #[arg(long)]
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
            let text = args.text.map(Zeroizing::new);
            let mut email = None;
            let (body, file_name, conversation_id) = if args.channel == "email" {
                anyhow::ensure!(
                    text.is_none(),
                    "email does not accept --text; provide the input envelope and body on stdin"
                );
                anyhow::ensure!(
                    args.conversation_id.is_none(),
                    "email does not accept --to; the recipient or draft belongs in stdin"
                );
                anyhow::ensure!(
                    args.reply_to.is_none(),
                    "email does not accept --reply-to; put thread in the stdin request"
                );
                anyhow::ensure!(
                    args.file.is_none(),
                    "email does not accept --file; put the attachment name and bytes on stdin"
                );
                let input = read_email_input()?;
                email = Some(input.email);
                (input.body, input.file_name, String::new())
            } else {
                let conversation_id = args
                    .conversation_id
                    .ok_or_else(|| anyhow::anyhow!("non-email send requires --to"))?;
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
                            &conversation_id,
                            path,
                            Some(&root),
                        )?;
                        (outbound.body, Some(file_name))
                    }
                    None => {
                        let text =
                            text.ok_or_else(|| anyhow::anyhow!("provide --text or --file"))?;
                        (emo_core::SecretBytes::from_zeroizing_text(text), None)
                    }
                };
                (body, file_name, conversation_id)
            };
            let client = ensure_running(&paths).await?;
            let body_base64 = body.to_base64_zeroizing();
            let mut conversation_id = conversation_id;
            if args.channel == "email" {
                let request = email
                    .as_mut()
                    .expect("email channel requires a parsed email request");
                if request
                    .get("draft")
                    .and_then(serde_json::Value::as_str)
                    .is_none()
                {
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
                            "next": "Every external email send requires explicit per-send owner approval. No trustworthy owner-provenance surface is configured, so delivery fails closed with human_approval_unavailable. Put the returned draft in the stdin email object to attempt delivery."
                        }))?
                    );
                    return Ok(ExitCode::SUCCESS);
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
                .await
                .map_err(|error| match error {
                    emo_core::EmoError::HumanApprovalUnavailable => {
                        anyhow::anyhow!("human_approval_unavailable: {error}")
                    }
                    other => other.into(),
                })?;
            match response {
                ResponseBody::Sent { sent } => println!("{}", serde_json::to_string_pretty(&sent)?),
                _ => anyhow::bail!("unexpected send response"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Recv(args) => {
            let client = ensure_running(&paths).await?;
            let start = Instant::now();
            let mut after = args.after.clone();
            let mut skipped_oversized = false;
            loop {
                let response = client
                    .request(DaemonCommand::ReadMessages {
                        conversation_id: args.conversation.clone(),
                        after: after.clone(),
                        limit: Some(args.limit),
                    })
                    .await?;
                let (messages, next_cursor, overflow) = match response {
                    ResponseBody::Messages {
                        messages,
                        next_cursor,
                        overflow,
                    } => (messages, next_cursor, overflow),
                    _ => anyhow::bail!("unexpected read response"),
                };
                if messages.is_empty()
                    && let Some(cursor) = next_cursor
                {
                    // An omitted oversized message is not an empty mailbox.
                    // Surface the omission even when later paging finds nothing.
                    skipped_oversized = true;
                    after = Some(cursor);
                    continue;
                }
                if !messages.is_empty() {
                    if skipped_oversized {
                        eprintln!(
                            "one or more messages exceeded the daemon IPC bound and were omitted"
                        );
                    }
                    if overflow {
                        eprintln!("message page reached the daemon bound; more messages remain");
                    }
                    print_messages(&messages, args.json, args.ids_only)?;
                    return Ok(ExitCode::SUCCESS);
                }
                if skipped_oversized {
                    eprintln!(
                        "one or more messages exceeded the daemon IPC bound and were omitted"
                    );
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
            EmailCommand::Approve { draft } => {
                anyhow::ensure!(
                    draft == "-",
                    "email approve requires --draft -; provide the handle on one stdin line"
                );
                let draft = read_single_bounded_stdin_line("email draft handle", 1024)?;
                approve_email_draft(&paths, draft.as_str()).await?;
                Ok(ExitCode::SUCCESS)
            }
        },
    }
}

fn read_single_bounded_stdin_line(label: &str, limit: usize) -> anyhow::Result<Zeroizing<String>> {
    let mut input = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let mut bytes = Zeroizing::new(Vec::new());
    let mut chunk = Zeroizing::new([0; 1024]);
    loop {
        let count = match input.read(&mut chunk[..]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        let end = chunk[..count]
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(count);
        anyhow::ensure!(
            bytes.len().saturating_add(end) <= limit,
            "{label} from stdin exceeds the size limit"
        );
        bytes.extend_from_slice(&chunk[..end]);
        chunk.zeroize();
        if end < count {
            break;
        }
    }
    std::str::from_utf8(&bytes).map_err(|_| anyhow::anyhow!("{label} is not UTF-8"))?;
    let mut value = String::from_utf8(std::mem::take(&mut *bytes))
        .map_err(|_| anyhow::anyhow!("{label} is not UTF-8"))?;
    if value.ends_with('\r') {
        value.pop();
    }
    if value.chars().next().is_some_and(char::is_whitespace)
        || value.chars().next_back().is_some_and(char::is_whitespace)
    {
        value.zeroize();
        anyhow::bail!("{label} from stdin has surrounding whitespace");
    }
    Ok(Zeroizing::new(value))
}

async fn approve_email_draft(paths: &emo_daemon::EmoPaths, draft: &str) -> anyhow::Result<()> {
    let client = ensure_running(paths).await?;
    let response = client
        .request(DaemonCommand::ReviewEmail {
            draft: draft.to_owned(),
        })
        .await?;
    let ResponseBody::EmailReview { review } = response else {
        anyhow::bail!("unexpected email review response");
    };
    println!("{}", serde_json::to_string_pretty(&review)?);
    // A TTY, typed string, or raw IPC caller is not human provenance. The
    // production integration point is a separate owner-only broker; until one
    // exists, this command must never report approval.
    anyhow::bail!(
        "human approval unavailable: no owner-provenance broker is configured; nothing was approved"
    )
}

const MAX_EMAIL_HEADER_BYTES: usize = 64 * 1024;

struct EmailCliInput {
    email: serde_json::Value,
    file_name: Option<String>,
    body: emo_core::SecretBytes,
}

fn read_email_input() -> anyhow::Result<EmailCliInput> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprintln!("Enter one JSON header line, then the body bytes, then press Ctrl-D:");
    }
    // Read directly from the descriptor into wiping storage. In particular, do
    // not use Stdin's shared buffer or a BufReader whose read-ahead could retain
    // body bytes outside a zeroizing owner.
    let mut input = std::fs::File::from(stdin.as_fd().try_clone_to_owned()?);
    let mut header = Zeroizing::new(Vec::new());
    let mut body_prefix = Zeroizing::new(Vec::new());
    let mut chunk = Zeroizing::new(vec![0; 8 * 1024]);
    loop {
        let count = match input.read(&mut chunk[..]) {
            Ok(0) => anyhow::bail!("email stdin is missing the JSON header line"),
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        if let Some(newline) = chunk[..count].iter().position(|byte| *byte == b'\n') {
            let before = &chunk[..newline];
            if header.len().saturating_add(before.len()) > MAX_EMAIL_HEADER_BYTES {
                anyhow::bail!("email JSON header from stdin exceeds the size limit");
            }
            header.extend_from_slice(before);
            body_prefix.extend_from_slice(&chunk[newline + 1..count]);
            break;
        }
        if header.len().saturating_add(count) > MAX_EMAIL_HEADER_BYTES {
            anyhow::bail!("email JSON header from stdin exceeds the size limit");
        }
        header.extend_from_slice(&chunk[..count]);
    }
    chunk.zeroize();
    if header.last() == Some(&b'\r') {
        header.pop();
    }
    let (email, file_name) = parse_email_input_header(&header)?;
    drop(header);
    let limit = emo_core::DEFAULT_MAX_MESSAGE_BYTES;
    let mut bytes = Zeroizing::new(vec![0; limit + 1]);
    let prefix_len = body_prefix.len();
    anyhow::ensure!(
        prefix_len <= limit,
        "email body from stdin exceeds the size limit"
    );
    bytes[..prefix_len].copy_from_slice(&body_prefix);
    drop(body_prefix);
    let mut used = prefix_len;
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
    if file_name.is_none() {
        anyhow::ensure!(
            std::str::from_utf8(&bytes[..used]).is_ok(),
            "email body from stdin is not UTF-8"
        );
    }
    bytes.truncate(used);
    Ok(EmailCliInput {
        email,
        file_name,
        body: emo_core::SecretBytes::from_zeroizing(bytes),
    })
}

fn parse_email_input_header(header: &[u8]) -> anyhow::Result<(serde_json::Value, Option<String>)> {
    let value = serde_json::from_slice::<serde_json::Value>(header)?;
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("email stdin header must contain a JSON object"))?;
    let (email, file_name) = if let Some(email) = object.get("email") {
        anyhow::ensure!(
            email.is_object(),
            "email stdin header `email` must contain a JSON object"
        );
        let file_name = object
            .get("file_name")
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow::anyhow!("email stdin `file_name` must be a string"))
            })
            .transpose()?;
        (email.clone(), file_name)
    } else {
        (value, None)
    };
    if let Some(name) = &file_name {
        anyhow::ensure!(
            !name.is_empty() && name.len() <= 255 && !name.chars().any(char::is_control),
            "email stdin attachment name is invalid"
        );
    }
    Ok((email, file_name))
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
    use super::parse_email_input_header;
    use serde_json::json;

    #[test]
    fn cli_email_stdin_header_accepts_direct_and_attachment_envelopes() {
        let (request, file_name) = parse_email_input_header(
            br#"{"from":"owner@example.test","to":["friend@example.test"]}"#,
        )
        .unwrap();
        assert_eq!(request["from"], "owner@example.test");
        assert_eq!(request["to"], json!(["friend@example.test"]));
        assert!(file_name.is_none());

        let (request, file_name) = parse_email_input_header(
            br#"{"email":{"draft":"email:draft:abc"},"file_name":"fixture.bin"}"#,
        )
        .unwrap();
        assert_eq!(request["draft"], "email:draft:abc");
        assert_eq!(file_name.as_deref(), Some("fixture.bin"));
    }

    #[test]
    fn cli_email_stdin_header_rejects_malformed_or_oversized_names() {
        assert!(parse_email_input_header(b"[]").is_err());
        assert!(parse_email_input_header(b"not-json").is_err());
        assert!(parse_email_input_header(br#"{"email":[],"file_name":"x"}"#).is_err());
        assert!(parse_email_input_header(br#"{"email":{},"file_name":7}"#).is_err());
        assert!(parse_email_input_header(br#"{"email":{},"file_name":""}"#).is_err());
        assert!(parse_email_input_header(br#"{"email":{},"file_name":"bad\nname"}"#).is_err());
    }
}
