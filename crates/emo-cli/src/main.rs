use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::{Args, Parser, Subcommand, error::ErrorKind};
use emo_api::{Application, Data, Operation, Outbound, ReadRequest, SendRequest, failure, success};
use emo_audit::AuditOptions;
use emo_audit::model::AuditMode;
use emo_cli::setup;
use emo_core::{EmoError, MessageView, SecretString, SendOutcome};
use emo_daemon::confirmation::{confirmation_key_from_env, line_send_confirmation_proof};
use emo_daemon::{Command as DaemonCommand, EmoPaths, IpcClient, ResponseBody, ensure_running};
use emo_plugin_host::PluginManager;
use emo_store::FactStore;
use zeroize::{Zeroize, Zeroizing};

#[derive(Debug, Parser)]
#[command(name = "emo", version, about = "Local Harness channel bridge")]
struct Cli {
    #[arg(long, global = true)]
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
        /// Proceed after reviewing known project-layer emo MCP overrides;
        /// setup still never rewrites or deletes those project settings.
        #[arg(long)]
        acknowledge_project_overrides: bool,
        /// Exclude a Harness from this run by adapter id. The client is
        /// neither detected nor written, and its config is never read.
        /// Repeat the flag to exclude more than one client.
        #[arg(long = "skip-harness", value_name = "ID")]
        skip_harness: Vec<String>,
        /// Fail the whole run before any write when a detected client's config
        /// is ambiguous or Antigravity has a conflicting user-scope emo entry.
        /// Dry-run needs a known absolute emo-mcp path to verify the Antigravity entry.
        /// By default those clients are isolated, and healthy clients still run.
        #[arg(long)]
        strict: bool,
        /// Write unverified Harness configs offline, without running MCP or contacting the daemon.
        /// Setup initializes the task-fact store itself under the setup lock.
        #[arg(long)]
        config_only: bool,
    },
    /// Print release-matched access guidance or its machine-readable assets, offline.
    AccessGuide {
        #[arg(long, value_enum, default_value = "guide")]
        format: AccessGuideFormat,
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
    /// Send a text message or local file. X, official iLink WeChat, and WhatsApp Cloud require human confirmation.
    Send(SendArgs),
    /// Approve and execute one exact pending LINE push after reviewing its content.
    ApproveLineSend(ApproveLineSendArgs),
    /// Read messages from the daemon's in-memory ring.
    Recv(RecvArgs),
    /// Cancel an active daemon-side wait by its caller-supplied id.
    CancelWait {
        #[arg(long)]
        wait_id: String,
    },
    /// Report webhook connection readiness and effective capabilities as JSON.
    Connections(ConnectionArgs),
    /// Report whether a desktop connector is configured for the daemon. The personal WeChat 4.2.1 AX connector is not loaded by the daemon. WeCom (wecom) is a separate official channel.
    DesktopStatus {
        #[arg(long, default_value = "wechat")]
        connector: String,
    },
    /// Compatibility command; listing native personal WeChat conversations is paused.
    DesktopConversations {
        #[arg(long, default_value = "wechat")]
        connector: String,
    },
    /// Compatibility command; reading native personal WeChat conversations is paused.
    DesktopConversation {
        #[arg(long, default_value = "wechat")]
        connector: String,
        #[arg(long)]
        target: String,
    },
    /// Audit daemon state and the no-message-persistence invariant.
    Doctor {
        #[arg(long)]
        offline: bool,
        #[arg(long, requires = "offline")]
        json: bool,
        /// Limit offline diagnostics to an implemented channel (repeatable).
        #[arg(long, value_name = "CHANNEL", requires = "offline")]
        channel: Vec<String>,
    },
    /// Manage local, explicitly trusted plugins.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
    /// Read-only audit command family.
    Audit(AuditArgs),
    /// Offline email onboarding helpers. These never start the daemon or use
    /// the network; providers remain internal details of the single email channel.
    Email {
        #[command(subcommand)]
        command: EmailCommand,
    },
    /// Official WeChat iLink QR login/logout; the token stays in daemon memory.
    Wechat {
        #[command(subcommand)]
        command: emo_cli::wechat::WechatCommand,
    },
    /// Owner-operated WhatsApp Cloud callback gateway and configuration doctor.
    Whatsapp {
        #[command(subcommand)]
        command: emo_cli::whatsapp::WhatsappCommand,
    },
}

#[derive(Clone, Debug, clap::ValueEnum)]
enum AccessGuideFormat {
    Guide,
    Manifest,
    Schema,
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
    /// Destination conversation. Required for every channel except email,
    /// which reads the recipient from its stdin request.
    conversation_id: Option<String>,
    /// Legacy: the message body. Prefer --text-stdin so the body never
    /// reaches argv or shell history. Email rejects --text outright.
    #[arg(long, conflicts_with_all = ["file", "text_stdin"])]
    text: Option<String>,
    #[arg(long, conflicts_with_all = ["text", "text_stdin"])]
    file: Option<PathBuf>,
    /// Read the message body from stdin.
    #[arg(long, conflicts_with_all = ["text", "file"])]
    text_stdin: bool,
    #[arg(long)]
    reply_to: Option<String>,
    /// Approval id printed by the first X, official iLink WeChat, or WhatsApp Cloud send invocation.
    #[arg(long, requires = "confirmation_code")]
    approval_id: Option<String>,
    /// One-time confirmation code printed for this exact X, WeChat, or WhatsApp Cloud target and body.
    #[arg(long, requires = "approval_id", value_parser = clap::value_parser!(SecretString))]
    confirmation_code: Option<SecretString>,
    /// Retained for compatibility; does not enable personal WeChat sends. Other channels ignore it.
    #[arg(long)]
    desktop_target_label: Option<String>,
}

/// Approve and execute one exact pending LINE push after reviewing it.
#[derive(Debug, Args)]
struct ApproveLineSendArgs {
    operation_id: String,
    /// Confirm without a prompt only when this command is explicitly run by the owner.
    #[arg(long)]
    yes: bool,
}

/// Stable non-success exit status for a send that only created an approval.
const APPROVAL_PENDING_EXIT_CODE: u8 = 3;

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
    let requested_json = std::env::args_os().skip(1).any(|arg| arg == "--json");
    let mut cli = match Cli::try_parse() {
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
            if requested_json {
                report_failure(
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
    cli.home = match resolve_home(cli.home.take(), std::env::var_os("EMO_HOME")) {
        Ok(home) => home,
        Err(error) => {
            if requested_json {
                report_failure(Operation::Unknown, "home-validation", &error);
            } else {
                eprintln!("emo: {}: {error}", emo_api::error_code(&error));
            }
            return ExitCode::from(emo_api::exit_code(&error));
        }
    };
    if let Command::AccessGuide { format } = &cli.command {
        let document = match format {
            AccessGuideFormat::Guide => setup::access_authority(),
            AccessGuideFormat::Manifest => setup::ACCESS_MANIFEST.to_owned(),
            AccessGuideFormat::Schema => setup::ACCESS_SCHEMA.to_owned(),
        };
        return match std::io::stdout().lock().write_all(document.as_bytes()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    let json = cli.json && uses_shared_envelope(&cli.command);
    if let Command::Doctor {
        offline: true,
        json: offline_json,
        channel,
    } = &cli.command
    {
        let paths = match paths_for_home(cli.home.as_ref()) {
            Ok(paths) => paths,
            Err(error) => {
                eprintln!("emo: {}: {error}", emo_api::error_code(&error));
                return ExitCode::from(emo_api::exit_code(&error));
            }
        };
        return match doctor_offline(&paths.root, *offline_json || cli.json, channel) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("emo doctor --offline: {error:#}");
                ExitCode::from(1)
            }
        };
    }
    let operation = operation_for(&cli.command);
    let request_id = emo_api::new_request_id(operation);
    match run(cli, operation, &request_id).await {
        Ok(code) => code,
        Err(error) => {
            if json {
                report_failure(operation, &request_id, &error);
            } else {
                // Human-mode diagnostics still carry the stable error code, so a
                // caller can branch on the same identifier the JSON envelope
                // exposes. The code is the machine contract; the prose after
                // it is diagnostic only.
                eprintln!("emo: {}: {error}", emo_api::error_code(&error));
            }
            ExitCode::from(emo_api::exit_code(&error))
        }
    }
}

/// Commands with a pre-existing presentation retain it even when global
/// `--json` is present. Their own raw JSON (for example offline doctor) is
/// handled inside the command rather than by the shared envelope.
fn uses_shared_envelope(command: &Command) -> bool {
    !matches!(
        command,
        Command::Setup { .. }
            | Command::Doctor { .. }
            | Command::DesktopStatus { .. }
            | Command::DesktopConversations { .. }
            | Command::DesktopConversation { .. }
    )
}

/// Human and machine output never share a stream: JSON successes go to stdout,
/// JSON failures go to stderr, and human diagnostics always go to stderr.
fn report_failure(operation: Operation, request_id: &str, error: &EmoError) {
    let envelope = failure(operation, error, request_id);
    eprintln!("{}", serde_json::to_string(&envelope).unwrap_or_default());
}

const AMBIGUOUS_HOME_ERROR: &str =
    "--home and EMO_HOME must refer to the same absolute path when both are set";

fn resolve_home(
    cli_home: Option<PathBuf>,
    env_home: Option<std::ffi::OsString>,
) -> Result<Option<PathBuf>, EmoError> {
    let cli_home = cli_home.map(validate_home).transpose()?;
    let env_home = env_home.map(PathBuf::from).map(validate_home).transpose()?;
    match (cli_home, env_home) {
        (Some(cli_home), Some(env_home)) if cli_home != env_home => {
            Err(EmoError::InvalidInput(AMBIGUOUS_HOME_ERROR.into()))
        }
        (Some(home), _) | (_, Some(home)) => Ok(Some(home)),
        (None, None) => Ok(None),
    }
}

fn validate_home(path: PathBuf) -> Result<PathBuf, EmoError> {
    setup::validate_home_path(&path)
        .map_err(|_| EmoError::InvalidInput(setup::ABSOLUTE_HOME_ERROR.into()))?;
    Ok(path)
}

fn paths_for_home(home: Option<&PathBuf>) -> Result<EmoPaths, EmoError> {
    let root = home.cloned().unwrap_or_else(|| EmoPaths::discover().root);
    validate_home(root.clone()).map(EmoPaths::from_home)
}

fn operation_for(command: &Command) -> Operation {
    match command {
        Command::Setup { .. } => Operation::Setup,
        Command::Harness { .. } | Command::AccessGuide { .. } => Operation::Unknown,
        Command::Status => Operation::DaemonStatus,
        Command::Channels => Operation::ChannelsList,
        Command::Send(_) => Operation::MessagesSend,
        // Approving a pending LINE operation executes that exact send.
        Command::ApproveLineSend(_) => Operation::MessagesSend,
        Command::Recv(args) if args.wait => Operation::MessagesWait,
        Command::Recv(_) => Operation::MessagesRead,
        Command::CancelWait { .. } => Operation::MessagesCancel,
        Command::Connections(_) => Operation::Unknown,
        Command::Doctor { .. } => Operation::Doctor,
        Command::Audit(_) | Command::Email { .. } | Command::Plugin { .. } => Operation::Unknown,
        Command::Wechat { .. } => Operation::Unknown,
        Command::Whatsapp { .. } => Operation::Unknown,
        Command::DesktopStatus { .. } => Operation::DesktopStatus,
        Command::DesktopConversations { .. } => Operation::DesktopConversations,
        Command::DesktopConversation { .. } => Operation::DesktopConversation,
    }
}

async fn run(cli: Cli, operation: Operation, request_id: &str) -> Result<ExitCode, EmoError> {
    let json = cli.json;
    let paths = paths_for_home(cli.home.as_ref())?;
    match cli.command {
        Command::AccessGuide { .. } => unreachable!("access guide is printed before runtime setup"),
        Command::Setup {
            dry_run,
            acknowledge_project_overrides,
            skip_harness,
            strict,
            config_only,
        } => {
            setup_command(
                &paths,
                dry_run,
                acknowledge_project_overrides,
                skip_harness,
                strict,
                config_only,
            )
            .await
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
            Ok(ExitCode::SUCCESS)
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
                        EmoError::InvalidInput(
                            "unsupported Harness adapter; see `emo harness list`".into(),
                        )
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
                            "configuration: default detection requires an existing strict-JSON file; EMO_OPENCODE_CONFIG_DIR may create opencode.json in an empty override directory; an existing opencode.jsonc fails closed; JSONC is unsupported"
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
                        emo_harness::Format::CopilotJson => println!(
                            "configuration: default detection requires an existing strict-JSON user config; COPILOT_HOME users set EMO_COPILOT_MCP_PATH; project MCP files are not written"
                        ),
                        emo_harness::Format::AmazonQJson => println!(
                            "configuration: certified only for the built-in default agent's legacy global mcp.json through useLegacyMcpJson; default detection requires that existing file or EMO_AMAZON_Q_MCP_PATH, directory/q-binary presence is insufficient, custom/user-default agents must opt in explicitly, and workspace .amazonq/mcp.json is not written"
                        ),
                        emo_harness::Format::KiloJson => println!(
                            "configuration: default detection requires an existing kilo.json; Kilo docs conflict on kilo.json versus standard kilo.jsonc and document no same-scope precedence, so coexisting supported global filenames fail closed; EMO_KILO_CONFIG_PATH may create an isolated exact file; JSONC fails closed"
                        ),
                        emo_harness::Format::OpenClawJson => println!(
                            "configuration: default detection requires an existing strict-JSON file; OPENCLAW_CONFIG_PATH users set EMO_OPENCLAW_CONFIG_PATH; normal JSON5 fails closed; $include on the document root, mcp, or mcp.servers fails closed before planning because included files are not read"
                        ),
                        emo_harness::Format::HermesYaml => println!(
                            "configuration: default detection requires an existing YAML config; EMO_HERMES_CONFIG_PATH may create an exact file; comments and safe root merges are preserved, duplicate keys use the complete consumer-equivalent YAML 1.1 boolean identities y/Y/yes/Yes/YES/true/True/TRUE/on/On/ON and n/N/no/No/NO/false/False/FALSE/off/Off/OFF, unsupported mapping keys and aliases or merge keys affecting mcp_servers or document-root anchors fail closed, and lazy mode is omitted without a prior live schema cache"
                        ),
                        emo_harness::Format::CodeBuddyJson => println!(
                            "configuration: existing .mcp.json required; JSONC comments and trailing commas are accepted inside .mcp.json with unrelated bytes preserved; .mcp.jsonc and deprecated fallback files are ignored; absolute CODEBUDDY_CONFIG_DIR selects <dir>/.mcp.json; EMO_CODEBUDDY_MCP_PATH is an exact file override"
                        ),
                        emo_harness::Format::QoderJson => println!(
                            "configuration: user settings.json mcpServers stdio schema; strict JSON only; absolute QODER_CONFIG_DIR selects <dir>/settings.json; EMO_QODER_SETTINGS_PATH is an exact file override"
                        ),
                        emo_harness::Format::WarpCliJson => println!(
                            "configuration: macOS ~/.warp_cli/.mcp.json global mcpServers stdio schema; strict JSON only; EMO_WARP_CLI_MCP_PATH is an exact file override"
                        ),
                        emo_harness::Format::OpenInterpreterToml => println!(
                            "configuration: current-mainline user mcp_servers.emo TOML only; the released pip package uses legacy YAML profiles, so default binary/directory/stale-TOML evidence is unsupported; only exact-file EMO_OPEN_INTERPRETER_CONFIG_PATH explicitly opts in; comments are preserved"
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
                        emo_harness::Format::AntigravityJson => println!(
                            "configuration: existing non-empty strict-JSON ~/.gemini/config/mcp_config.json required; stdio mcpServers.emo uses command/args/env only. Missing or empty config must be initialized in the official UI; invalid or symlinked configs are skipped. A different user-scope emo entry is never overwritten: setup skips it by default and --strict fails before writes. Dry-run without a known absolute emo-mcp path reports the comparison as unverified. Project .agents/mcp_config.json is checked read-only for an emo entry; its precedence is not claimed"
                        ),
                        _ => {}
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Send(args) => {
            // Reject a blank explicit desktop label from local arguments before
            // starting or contacting the daemon. MCP applies the same preflight.
            validate_desktop_target_label(args.desktop_target_label.as_deref())?;
            // Microsoft Teams is text-only and has no reply target.
            if args.channel == "teams" && args.reply_to.is_some() {
                return Err(EmoError::InvalidInput(
                    "Microsoft Teams replies are unsupported".into(),
                ));
            }
            // WhatsApp Cloud currently supports new text sends only. Reply
            // references and file sends are rejected before daemon contact.
            if args.channel == "whatsapp" && args.reply_to.is_some() {
                return Err(EmoError::InvalidInput(
                    "WhatsApp Cloud replies are unsupported".into(),
                ));
            }
            // The LINE channel is owner-confirmed. A LINE send is always
            // prepared first and is only transmitted after the owner confirms
            // that exact operation, so it never shares the direct-send path.
            if args.channel == "line" {
                let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                if !interactive {
                    configured_home_for_child(&paths)?;
                }
                let conversation_id = args
                    .conversation_id
                    .clone()
                    .ok_or_else(|| EmoError::InvalidInput("non-email send requires --to".into()))?;
                let text = if args.text_stdin {
                    read_stdin_text().await?
                } else if let Some(text) = args.text.clone() {
                    text
                } else {
                    return Err(EmoError::InvalidInput(
                        "provide exactly one of --text or --text-stdin".into(),
                    ));
                };
                // Route through the shared helper so the LINE owner-confirmation
                // rule and the direct-send rule have exactly one definition.
                let command = outgoing_send_command(
                    args.channel.clone(),
                    conversation_id,
                    BASE64.encode(text.as_bytes()),
                    args.file
                        .as_ref()
                        .and_then(|path| path.file_name())
                        .map(|name| name.to_string_lossy().into_owned()),
                    args.reply_to.clone(),
                    args.desktop_target_label.clone(),
                )?;
                let client = ensure_running(&paths).await?;
                let response = client.request(command).await?;
                let ResponseBody::LineSendPrepared { prepared } = response else {
                    return Err(EmoError::InvalidInput(
                        "unexpected LINE preparation response".into(),
                    ));
                };
                if interactive {
                    confirm_line_send_interactively(&client, prepared)
                        .await
                        .map_err(into_emo_error)?;
                } else {
                    // Non-interactive callers receive metadata only. The
                    // owner retrieves the exact body in a visible terminal.
                    println!("{}", serde_json::to_string_pretty(&prepared)?);
                    let approval_command = line_approval_command(&paths, &prepared.operation_id)?;
                    eprintln!(
                        "LINE send prepared; run `{approval_command}` from a terminal where both stdin and stderr are visible before it expires."
                    );
                }
                return Ok(ExitCode::SUCCESS);
            }
            // A confirmed send is the second half of the two-step human
            // confirmation flow. It bypasses the email preparation path and
            // goes straight to the daemon with the one-time code. The daemon
            // rechecks the exact channel, destination, and body digest before
            // consuming the approval.
            //
            // This branch runs before the general send branch so it never
            // inherits that branch's file semantics, and it reads the body
            // exactly once. The confirmed body must be byte-identical to the
            // body the daemon hashed into the approval, so a second stdin read
            // would see EOF and reject a valid confirmation.
            if let (Some(approval_id), Some(confirmation_code)) =
                (args.approval_id.clone(), args.confirmation_code.clone())
            {
                if !supports_cli_approval(&args.channel) {
                    return Err(EmoError::InvalidInput(
                        "confirmed send is supported only for X, official iLink WeChat, WhatsApp Cloud, and WeChat Customer Service text messages".into(),
                    ));
                }
                let conversation_id = args.conversation_id.clone().ok_or(
                    EmoError::InvalidInput("non-email send requires --to".into()),
                )?;
                // A confirmed send is text-only.
                let outbound = if args.text_stdin {
                    Outbound::Text(Zeroizing::new(read_stdin_text().await?))
                } else if let Some(text) = args.text.clone() {
                    Outbound::Text(zeroize::Zeroizing::new(text))
                } else if args.file.is_some() {
                    return Err(EmoError::InvalidInput(
                        "confirmed send requires a text body; use --text or --text-stdin".into(),
                    ));
                } else {
                    return Err(EmoError::InvalidInput(
                        "provide exactly one of --text or --text-stdin".into(),
                    ));
                };
                let app =
                    Application::connect_with_request_id(&paths, operation, request_id).await?;
                let request = SendRequest {
                    channel: args.channel.clone(),
                    conversation_id,
                    outbound,
                    reply_to: None,
                    email: None,
                    desktop_target_label: args.desktop_target_label.clone(),
                };
                let sent = app
                    .send_confirmed(&request, &approval_id, confirmation_code.as_str())
                    .await?;
                let outcome = SendOutcome::sent(sent);
                return print_send_outcome(&outcome).map_err(into_emo_error);
            }
            // Validate and materialize all local input before starting or
            // contacting the daemon. Invalid stdin/files must have no daemon
            // side effect, and must not be masked by daemon_unavailable.
            let mut email_body = None;
            let mut email_file_name = None;
            let (outbound, email, mut conversation_id) = if args.channel == "email" {
                if args.text.is_some() {
                    return Err(EmoError::InvalidInput(
                        "email does not accept --text; provide the input envelope and body on stdin"
                            .into(),
                    ));
                }
                if args.conversation_id.is_some() {
                    return Err(EmoError::InvalidInput(
                        "email does not accept --to; the recipient or draft belongs in stdin"
                            .into(),
                    ));
                }
                if args.reply_to.is_some() {
                    return Err(EmoError::InvalidInput(
                        "email does not accept --reply-to; put thread in the stdin request".into(),
                    ));
                }
                if args.file.is_some() {
                    return Err(EmoError::InvalidInput(
                        "email does not accept --file; put the attachment name and bytes on stdin"
                            .into(),
                    ));
                }
                let input = read_email_input().map_err(into_emo_error)?;
                email_body = Some(input.body.clone());
                email_file_name = input.file_name.clone();
                // The email body may carry a binary attachment, so it travels
                // as bytes rather than as text.
                (
                    Outbound::Bytes(input.body.clone()),
                    Some(input.email),
                    String::new(),
                )
            } else {
                let conversation_id = args
                    .conversation_id
                    .clone()
                    .ok_or_else(|| EmoError::InvalidInput("non-email send requires --to".into()))?;
                let outbound = if args.text_stdin {
                    Outbound::Text(Zeroizing::new(read_stdin_text().await?))
                } else if let Some(text) = args.text.clone() {
                    Outbound::Text(zeroize::Zeroizing::new(text))
                } else if let Some(path) = args.file {
                    // Google Chat, Microsoft Teams, WhatsApp Cloud, and
                    // WeChat Customer Service are text-only channels.
                    if matches!(
                        args.channel.as_str(),
                        "googlechat" | "teams" | "whatsapp" | "wechat-kf"
                    ) {
                        let display_name = match args.channel.as_str() {
                            "whatsapp" => "WhatsApp Cloud",
                            "googlechat" => "Google Chat",
                            "wechat-kf" => "WeChat Customer Service",
                            _ => "Microsoft Teams",
                        };
                        return Err(EmoError::InvalidInput(format!(
                            "{display_name} supports text sends only; file_path is unsupported"
                        )));
                    }
                    let (_, file_name) = emo_api::resolve_outbound_file(&path)?;
                    Outbound::File { path, file_name }
                } else {
                    return Err(EmoError::InvalidInput(
                        "provide exactly one of --text, --text-stdin, or --file".into(),
                    ));
                };
                (outbound, None, conversation_id)
            };
            let app = Application::connect_with_request_id(&paths, operation, request_id).await?;
            if args.channel == "email" {
                let request = email.as_ref().ok_or(EmoError::InvalidInput(
                    "email send requires a parsed email request".into(),
                ))?;
                if request
                    .get("draft")
                    .and_then(serde_json::Value::as_str)
                    .is_none()
                {
                    // Preparation retains the actual intent only in daemon
                    // memory. IPC and task facts receive an opaque handle.
                    let body = email_body
                        .as_ref()
                        .ok_or(EmoError::InvalidInput("email body is missing".into()))?;
                    let prepared = app
                        .prepare_email(request, body, email_file_name.as_deref())
                        .await?;
                    if json {
                        let data = Data::EmailPrepared { prepared };
                        println!(
                            "{}",
                            serde_json::to_string(&success(operation, data, request_id))?
                        );
                    } else {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "prepared": prepared,
                                "next": "Every external email send requires explicit per-send owner approval. No trustworthy owner-provenance surface is configured, so delivery fails closed with human_approval_unavailable. Put the returned draft in the stdin email object to attempt delivery."
                            }))?
                        );
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                let draft = request
                    .get("draft")
                    .and_then(serde_json::Value::as_str)
                    .ok_or(EmoError::InvalidInput("email draft is missing".into()))?;
                conversation_id = draft.to_owned();
            }
            let request = SendRequest {
                channel: args.channel.clone(),
                conversation_id,
                outbound,
                reply_to: args.reply_to.clone(),
                email,
                desktop_target_label: args.desktop_target_label.clone(),
            };
            let sent = match app.send(&request).await {
                Ok(sent) => sent,
                Err(EmoError::SendConfirmationRequired) => {
                    // The channel requires an explicit human confirmation. The
                    // first call only creates a bounded in-memory approval;
                    // nothing is transmitted until the code comes back.
                    if !supports_cli_approval(&args.channel) {
                        return Err(EmoError::SendConfirmationRequired);
                    }
                    let preview = app.prepare_send(&request).await?;
                    return print_send_outcome(&SendOutcome::approval_pending(preview))
                        .map_err(into_emo_error);
                }
                Err(error) => return Err(error),
            };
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
            Ok(ExitCode::SUCCESS)
        }
        Command::ApproveLineSend(args) => {
            require_visible_owner_surface(
                std::io::stdin().is_terminal(),
                std::io::stderr().is_terminal(),
            )
            .map_err(into_emo_error)?;
            let client = ensure_running(&paths).await?;
            let response = client
                .request(DaemonCommand::GetLineSendPending {
                    operation_id: args.operation_id.clone(),
                })
                .await?;
            let ResponseBody::LineSendPending { pending } = response else {
                return Err(EmoError::InvalidInput(
                    "unexpected LINE pending-operation response".into(),
                ));
            };
            if args.yes {
                print_pending_line_send(&pending).map_err(into_emo_error)?;
                eprintln!("Explicit --yes approval was supplied for this exact LINE operation.");
            } else {
                prompt_for_line_send_approval(&pending).map_err(into_emo_error)?;
            }
            execute_confirmed_line_send(&client, &pending)
                .await
                .map_err(into_emo_error)?;
            Ok(ExitCode::SUCCESS)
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
                    let data = if args.ids_only {
                        Data::WaitReferences {
                            envelopes: outcome
                                .messages
                                .into_iter()
                                .map(|message| message.envelope.clone())
                                .collect(),
                            timed_out: outcome.timed_out,
                        }
                    } else {
                        Data::Wait {
                            messages: outcome.messages,
                            timed_out: outcome.timed_out,
                        }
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
                // The daemon omits an individual message that exceeds the IPC
                // line bound rather than truncating it. Page past it using the
                // advertised cursor and report the omission instead of
                // presenting an empty mailbox as a complete answer.
                let mut after = args.after.clone();
                let mut skipped_oversized = false;
                loop {
                    let page = app
                        .read(&ReadRequest {
                            conversation_id: args.conversation.clone(),
                            after: after.clone(),
                            limit: Some(args.limit),
                        })
                        .await?;
                    if page.messages.is_empty()
                        && let Some(cursor) = page.next_cursor.clone()
                    {
                        // An omitted oversized message is not an empty mailbox.
                        // Surface the omission even when later paging finds nothing.
                        skipped_oversized = true;
                        after = Some(cursor);
                        continue;
                    }
                    if !page.messages.is_empty() {
                        if skipped_oversized {
                            eprintln!(
                                "one or more messages exceeded the daemon IPC bound and were omitted"
                            );
                        }
                        if page.overflow {
                            eprintln!(
                                "message page reached the daemon bound; more messages remain"
                            );
                        }
                        if json {
                            let data = if args.ids_only {
                                Data::MessageReferences {
                                    envelopes: page
                                        .messages
                                        .into_iter()
                                        .map(|message| message.envelope.clone())
                                        .collect(),
                                }
                            } else {
                                Data::Messages {
                                    messages: page.messages,
                                }
                            };
                            println!(
                                "{}",
                                serde_json::to_string(&success(operation, data, request_id))?
                            );
                        } else {
                            print_messages(&page.messages, args.ids_only);
                        }
                        return Ok(ExitCode::SUCCESS);
                    }
                    if skipped_oversized {
                        eprintln!(
                            "one or more messages exceeded the daemon IPC bound and were omitted"
                        );
                    }
                    return Ok(ExitCode::SUCCESS);
                }
            }
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
                _ => {
                    return Err(EmoError::Ipc(
                        "unexpected connection status response".into(),
                    ));
                }
            };
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
            Ok(if error.is_some() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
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
            Ok(if error.is_some() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Doctor {
            offline,
            json,
            channel,
        } => {
            if offline {
                return doctor_offline(&paths.root, json, &channel).map_err(into_emo_error);
            }
            for id in &channel {
                if emo_onboarding::channel(id).is_none() {
                    return Err(EmoError::InvalidInput(format!(
                        "unknown channel `{id}`; implemented channels: {}",
                        emo_onboarding::channel_ids().join(", ")
                    )));
                }
            }
            doctor(&paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Plugin { command } => {
            manage_plugin(&paths, command).map_err(into_emo_error)?;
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
                })
                .map_err(into_emo_error)?;
                let rendered = serde_json::to_string_pretty(&outcome.report)?;
                println!("{rendered}");
                if outcome.blocking {
                    return Err(EmoError::InvalidInput("isolation guard failed".into()));
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Wechat { command } => {
            let client = ensure_running(&paths).await?;
            emo_cli::wechat::run(&client, command, json).await
        }
        Command::Whatsapp { command } => match command {
            emo_cli::whatsapp::WhatsappCommand::Gateway(args) => {
                emo_cli::whatsapp::run_gateway(args, paths.webhook_socket()).await
            }
            emo_cli::whatsapp::WhatsappCommand::Doctor(args) => {
                emo_cli::whatsapp::run_doctor(args, json).await
            }
        },
        Command::Email { command } => match command {
            EmailCommand::Discover { address, json } => {
                let address = read_discovery_address(address).map_err(into_emo_error)?;
                let result =
                    emo_email_onboarding::discover_email(&address).map_err(into_emo_error)?;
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
                if draft != "-" {
                    return Err(EmoError::InvalidInput(
                        "email approve requires --draft -; provide the handle on one stdin line"
                            .into(),
                    ));
                }
                let draft = read_single_bounded_stdin_line("email draft handle", 1024)
                    .map_err(into_emo_error)?;
                approve_email_draft(&paths, draft.as_str())
                    .await
                    .map_err(into_emo_error)?;
                Ok(ExitCode::SUCCESS)
            }
        },
    }
}

/// Convert a helper error into an `EmoError` without erasing a stable code.
///
/// Several CLI helpers return `anyhow::Result` even though the underlying
/// failure is an `EmoError` that carries the machine-readable code (for example
/// `delivery_outcome_unknown` or `channel_authorization_revoked`). Wrapping
/// every such error as `InvalidInput` would drop that code and move the exit
/// status into the usage class, which is wrong for a runtime delivery outcome.
/// Recover the original `EmoError` when it is the concrete cause; only genuine
/// input/parse failures become `InvalidInput`.
fn into_emo_error(error: impl Into<anyhow::Error>) -> EmoError {
    let error = error.into();
    match error.downcast::<EmoError>() {
        Ok(error) => error,
        Err(error) => EmoError::InvalidInput(error.to_string()),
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

fn manage_plugin(paths: &EmoPaths, command: PluginCommand) -> anyhow::Result<()> {
    let manager = PluginManager::new(paths.root.join("plugins"), env!("CARGO_PKG_VERSION"));
    match command {
        PluginCommand::List => {
            for plugin in manager.list()? {
                println!(
                    "{} {} {:?} {}{}",
                    plugin.manifest.id,
                    plugin.manifest.version,
                    plugin.manifest.plugin_type,
                    if plugin.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    if plugin.core_compatible {
                        ""
                    } else {
                        " incompatible-with-this-core"
                    },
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
                object.insert("core_compatible".into(), plugin.core_compatible.into());
            }
            println!("{}", serde_json::to_string_pretty(&manifest)?);
            if !plugin.core_compatible {
                eprintln!(
                    "emo: this plugin package is not compatible with this core version; \
                     it is not loaded and cannot be enabled. Stop the daemon, then run \
                     `emo plugin disable {id}`, `emo plugin remove {id}`, and reinstall a \
                     package built for this core version."
                );
            }
        }
    }
    Ok(())
}

fn require_stopped_daemon(paths: &EmoPaths) -> anyhow::Result<std::fs::File> {
    emo_cli::plugin::require_stopped_daemon(paths)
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

/// Local preflight for the optional desktop display label. A blank label is a
/// caller error and is rejected before any daemon connection; a missing label
/// is enforced by the daemon per channel. The value is never echoed.
fn validate_desktop_target_label(label: Option<&str>) -> Result<(), EmoError> {
    if label.is_some_and(|label| label.trim().is_empty()) {
        return Err(EmoError::InvalidInput(
            "desktop_target_label must not be empty when provided".into(),
        ));
    }
    Ok(())
}

/// Whether the CLI may drive this channel's explicit owner-approval flow.
///
/// The WeChat Customer Service channel is included because every outbound
/// message must carry a single-use owner approval bound to the channel, the
/// destination, and the body. The CLI is an owner-operated surface, so it is
/// the place where that approval is produced and consumed.
fn supports_cli_approval(channel: &str) -> bool {
    // WhatsApp Cloud sends are prepared and confirmed in the CLI exactly like
    // X and official iLink WeChat: the daemon refuses a direct send, and the
    // owner copies the one-time code from the preview back into the command.
    matches!(channel, "x" | "wechat" | "whatsapp" | "wechat-kf")
}

/// Route one outbound CLI send to the daemon command that carries it.
///
/// LINE is owner-confirmed, so a LINE send never selects the direct-send
/// path: it always becomes a preparation that the owner confirms separately.
fn outgoing_send_command(
    channel: String,
    conversation_id: String,
    body_base64: String,
    file_name: Option<String>,
    reply_to: Option<String>,
    desktop_target_label: Option<String>,
) -> Result<DaemonCommand, EmoError> {
    if channel == "line" {
        if file_name.is_some() {
            return Err(EmoError::InvalidInput(
                "LINE supports text sends only".into(),
            ));
        }
        if reply_to.is_some() {
            return Err(EmoError::InvalidInput(
                "LINE reply is unavailable until an owner-approved inbound path exists".into(),
            ));
        }
        Ok(DaemonCommand::PrepareLineSend {
            conversation_id,
            // The LINE preparation body travels like every other outbound
            // body: as a zeroizing buffer that is wiped when the request is
            // dropped.
            body_base64: Zeroizing::new(body_base64),
        })
    } else {
        Ok(DaemonCommand::SendMessage {
            channel,
            conversation_id,
            body_base64: Zeroizing::new(body_base64),
            file_name,
            reply_to,
            // The CLI has no email draft handle: the email channel is driven
            // through the dedicated prepare/review/approve path.
            email: None,
            desktop_target_label,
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
    // A delivered send is success even when only the task-fact recording
    // failed. Do not turn it into an error that invites a duplicate retry.
    let recording_failed = matches!(&response, ResponseBody::SentButRecordingFailed { .. });
    let sent = match response {
        ResponseBody::Sent { sent } | ResponseBody::SentButRecordingFailed { sent } => sent,
        _ => anyhow::bail!("unexpected LINE confirmation response"),
    };
    println!("{}", serde_json::to_string_pretty(&sent)?);
    if recording_failed {
        eprintln!("SENT, but task-fact recording failed; do not retry this approved send.");
    }
    Ok(())
}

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

fn print_send_outcome(outcome: &SendOutcome) -> anyhow::Result<ExitCode> {
    // Write JSON directly to stdout. In particular, do not create an ordinary
    // formatting String containing the one-time confirmation code.
    let exit_code = {
        let stdout = std::io::stdout();
        let mut output = stdout.lock();
        write_send_outcome(outcome, &mut output)?
    };

    if let Some(notice) = send_outcome_notice(outcome) {
        eprintln!("{notice}");
    }
    Ok(exit_code)
}

fn write_send_outcome<W: Write>(outcome: &SendOutcome, output: &mut W) -> anyhow::Result<ExitCode> {
    serde_json::to_writer_pretty(&mut *output, outcome)?;
    writeln!(output)?;
    output.flush()?;
    Ok(send_outcome_exit_code(outcome))
}

fn send_outcome_notice(outcome: &SendOutcome) -> Option<&'static str> {
    match outcome {
        SendOutcome::ApprovalPending { .. } => Some(
            "NOT SENT: explicit confirmation required for this exact channel, target, and body. \
             Review the approval_pending preview, then repeat the exact command using \
             its approval_id and confirmation_code before the daemon-controlled approval TTL expires.",
        ),
        SendOutcome::NotSent { .. } => Some("NOT SENT: human confirmation is required."),
        SendOutcome::SentButRecordingFailed { .. } => {
            Some("SENT, but task-fact recording failed; do not retry this approved send.")
        }
        SendOutcome::Sent { .. } => None,
    }
}

fn send_outcome_exit_code(outcome: &SendOutcome) -> ExitCode {
    if outcome.is_success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(APPROVAL_PENDING_EXIT_CODE)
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

/// Read stdin to EOF without blocking the async runtime. The input is bounded
/// to max+1 bytes and must terminate within 30 seconds; a reader thread may be
/// detached on timeout, but it cannot retain more than this bounded buffer.
async fn read_stdin_text() -> Result<String, EmoError> {
    read_text_with_deadline(Duration::from_secs(30), || {
        let mut bytes = Vec::with_capacity(emo_core::DEFAULT_MAX_MESSAGE_BYTES.min(8192));
        std::io::stdin()
            .take((emo_core::DEFAULT_MAX_MESSAGE_BYTES as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    })
    .await
}

async fn read_text_with_deadline<F>(eof_deadline: Duration, read: F) -> Result<String, EmoError>
where
    F: FnOnce() -> std::io::Result<Vec<u8>> + Send + 'static,
{
    let max_bytes = emo_core::DEFAULT_MAX_MESSAGE_BYTES;
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read());
    });
    let bytes = match tokio::time::timeout(eof_deadline, rx).await {
        Err(_) => {
            return Err(EmoError::InvalidInput(
                "--text-stdin did not reach EOF within 30 seconds".into(),
            ));
        }
        Ok(Err(_)) => return Err(EmoError::Unavailable),
        Ok(Ok(Err(error))) => return Err(EmoError::Io(error)),
        Ok(Ok(Ok(bytes))) => bytes,
    };
    if bytes.is_empty() {
        return Err(EmoError::InvalidInput(
            "--text-stdin requires a non-empty body on stdin".into(),
        ));
    }
    if bytes.len() > max_bytes {
        // Only max+1 bytes were read, so report the observed bounded size as
        // "at least" rather than claiming the full stdin length.
        return Err(EmoError::MessageTooLarge {
            size: max_bytes.saturating_add(1),
            limit: max_bytes,
        });
    }
    String::from_utf8(bytes)
        .map_err(|_| EmoError::InvalidInput("--text-stdin must contain valid UTF-8".into()))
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

async fn setup_command(
    paths: &EmoPaths,
    dry_run: bool,
    acknowledge_project_overrides: bool,
    skip_harness: Vec<String>,
    strict: bool,
    config_only: bool,
) -> Result<ExitCode, EmoError> {
    if !dry_run {
        configured_home_for_child(paths)?;
    }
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
        acknowledge_project_overrides,
    )
    .map_err(|error| EmoError::Channel(format!("{error:#}")))?;
    let plugins = PluginManager::new(paths.root.join("plugins"), env!("CARGO_PKG_VERSION"));
    let policy = setup::SetupPolicy {
        strict,
        config_only,
    };
    let mut report = setup::plan_with_plugins_and_policy(&options, &plugins, &skip_harness, policy)
        .await
        .map_err(|error| EmoError::Channel(format!("{error:#}")))?;
    if dry_run {
        println!("dry run: no files written; neither the daemon nor MCP was probed");
        setup::print_report(&report);
        return Ok(ExitCode::SUCCESS);
    }

    if config_only {
        // Config-only setup never starts, pings, stops, or otherwise touches
        // a daemon. `apply` initializes the task-fact store under the setup
        // lock so the configs point at a valid home, and the daemon opens the
        // same store later when the owner starts it.
        setup::apply(&mut report).map_err(|error| EmoError::Channel(format!("{error:#}")))?;
        setup::print_report(&report);
        println!(
            "config-only setup: Harness configs written (UNVERIFIED). Neither MCP nor the \
             daemon was probed. Rerun ordinary `emo --home <home> setup` for the same configured absolute home before connecting a Harness."
        );
        return Ok(ExitCode::SUCCESS);
    }

    // The daemon owns the exclusive home lock and initializes the
    // task-fact store before Harness config may be written.
    let client = ensure_running(paths).await.map_err(|error| match error {
        EmoError::DaemonIncompatible => error,
        _ => EmoError::Channel(format!(
            "daemon startup failed: {error}. Build the workspace and ensure \
             emo-daemon is on PATH or set EMO_DAEMON_BIN. No Harness config was written."
        )),
    })?;
    setup::verify_mcp_surface(&report.mcp_command, &report.emo_home)
        .await
        .map_err(|error| {
            EmoError::Channel(format!(
                "MCP verification failed: {error:#}. Install the matching emo-mcp or set \
                 EMO_MCP_BIN to its absolute path. No Harness config was written."
            ))
        })?;
    // Revalidate the peer after the separate MCP surface check and before
    // writing configs or claiming daemon readiness.
    let ResponseBody::Channels { channels } = client.request(DaemonCommand::ListChannels).await?
    else {
        return Err(EmoError::Ipc("unexpected channels response".into()));
    };
    let skipped = setup::SkippedHarnesses::summarize(&report);
    setup::apply(&mut report).map_err(|error| EmoError::Channel(format!("{error:#}")))?;
    setup::print_report(&report);
    println!("daemon ready at {}", paths.socket().display());
    print_channel_summary(paths, &channels)?;
    if skipped.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("{skipped}");
        Ok(ExitCode::FAILURE)
    }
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
                    reason.remediation
                );
            }
        }
        println!("exit code: {}", report.exit_code);
    }
    Ok(ExitCode::from(report.exit_code))
}

async fn doctor(paths: &EmoPaths) -> Result<(), EmoError> {
    let client = ensure_running(paths).await?;
    // Include the running daemon's WAL here. The offline path instead opens
    // an immutable snapshot and skips when a pending WAL is present.
    let store = FactStore::open_existing(paths.database())
        .map_err(|error| EmoError::Channel(error.to_string()))?;
    let schema = emo_onboarding::audit_store_schema(&store);
    if schema.status != emo_onboarding::CheckStatus::Pass {
        return Err(EmoError::Channel(format!(
            "no message persistence: FAIL ({})",
            schema
                .reason
                .map_or("schema_unreadable", |reason| reason.code)
        )));
    }
    let ResponseBody::Status {
        ring, task_facts, ..
    } = client.request(DaemonCommand::Status).await?
    else {
        return Err(EmoError::Ipc("unexpected status response".into()));
    };
    let ResponseBody::Channels { channels } = client.request(DaemonCommand::ListChannels).await?
    else {
        return Err(EmoError::Ipc("unexpected channels response".into()));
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
                "    {}: connected={} send_text={} send_file={} download={} readiness={}",
                channel.id,
                channel.connected,
                channel.can_send_text,
                channel.can_send_file,
                channel.can_download,
                channel.readiness.map_or_else(
                    || "not_reported".to_owned(),
                    |value| value.code().to_owned()
                )
            );
        }
    }
    println!("promise: emo 客户端不持久化消息（平台自身行为不属于此承诺）");
    Ok(())
}

fn configured_home_for_child(paths: &EmoPaths) -> Result<&Path, EmoError> {
    validate_home(paths.root.clone())?;
    let home = paths.root.to_str().ok_or_else(|| {
        EmoError::InvalidInput(
            "configured home must be valid UTF-8 for child command routing".into(),
        )
    })?;
    if home.chars().any(|character| {
        character.is_control()
            || matches!(character, '\u{2028}' | '\u{2029}')
            || is_unicode_format_control(character)
    }) {
        return Err(EmoError::InvalidInput(
            "configured home contains terminal control characters".into(),
        ));
    }
    Ok(&paths.root)
}

fn shell_quote(value: &str) -> Result<String, EmoError> {
    if value.chars().any(|character| {
        character.is_control()
            || matches!(character, '\u{2028}' | '\u{2029}')
            || is_unicode_format_control(character)
    }) {
        return Err(EmoError::InvalidInput(
            "configured home contains terminal control characters".into(),
        ));
    }
    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}

fn configured_home_argument(paths: &EmoPaths) -> Result<String, EmoError> {
    let home = configured_home_for_child(paths)?;
    shell_quote(
        home.to_str()
            .expect("configured home was validated as UTF-8"),
    )
}

fn line_approval_command(paths: &EmoPaths, operation_id: &str) -> Result<String, EmoError> {
    let home = configured_home_argument(paths)?;
    let operation_id = shell_quote(operation_id)?;
    Ok(format!(
        "EMO_HOME={home} emo --home {home} approve-line-send {operation_id}"
    ))
}

fn setup_retry_command(paths: &EmoPaths) -> Result<String, EmoError> {
    let home = configured_home_argument(paths)?;
    Ok(format!("EMO_HOME={home} emo --home {home} setup"))
}

fn daemon_stop_command(paths: &EmoPaths) -> Result<String, EmoError> {
    let home = configured_home_argument(paths)?;
    Ok(format!("EMO_HOME={home} emo-daemon stop --home {home}"))
}

fn print_channel_summary(
    paths: &EmoPaths,
    channels: &[emo_core::ChannelInfo],
) -> Result<(), EmoError> {
    let setup_command = setup_retry_command(paths)?;
    let stop_command = daemon_stop_command(paths)?;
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
            "runtime: set a host-native adapter's credentials in the environment \
             that starts emo-daemon, or install and enable the Feishu/WeCom channel \
             plugin, then run `{stop_command}` and `{setup_command}` again"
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

#[cfg(test)]
mod access_contract_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use super::read_discovery_address_from;
    use rustix::fs::fcntl_getfl;
    use rustix::process::{Pid, Signal, kill_process};
    use std::cell::Cell;
    use std::io::Write;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::process::{Command as ProcessCommand, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn home_resolution_accepts_absolute_values_and_preserves_explicit_binding() {
        let explicit = PathBuf::from("/fixture/explicit-home");
        assert_eq!(
            resolve_home(Some(explicit.clone()), None).unwrap(),
            Some(explicit.clone())
        );
        assert_eq!(
            resolve_home(None, Some("/fixture/env-home".into())).unwrap(),
            Some(PathBuf::from("/fixture/env-home"))
        );
        assert_eq!(
            resolve_home(
                Some(explicit.clone()),
                Some(explicit.as_os_str().to_owned())
            )
            .unwrap(),
            Some(explicit)
        );
    }

    #[test]
    fn child_commands_preserve_the_configured_absolute_home() {
        let paths = EmoPaths::from_home("/fixture/configured home/owner's-home");
        assert_eq!(
            line_approval_command(&paths, "line-op-1").unwrap(),
            "EMO_HOME='/fixture/configured home/owner'\\''s-home' emo --home '/fixture/configured home/owner'\\''s-home' approve-line-send 'line-op-1'"
        );
        assert_eq!(
            setup_retry_command(&paths).unwrap(),
            "EMO_HOME='/fixture/configured home/owner'\\''s-home' emo --home '/fixture/configured home/owner'\\''s-home' setup"
        );
        assert_eq!(
            daemon_stop_command(&paths).unwrap(),
            "EMO_HOME='/fixture/configured home/owner'\\''s-home' emo-daemon stop --home '/fixture/configured home/owner'\\''s-home'"
        );
    }

    #[test]
    fn child_commands_fail_closed_for_an_invalid_home() {
        let paths = EmoPaths::from_home("relative-home");
        assert!(line_approval_command(&paths, "line-op-1").is_err());
        assert!(setup_retry_command(&paths).is_err());

        let unsafe_operation_paths = EmoPaths::from_home("/fixture/configured-home");
        let safe_operation_command =
            line_approval_command(&unsafe_operation_paths, "line-op; touch /tmp/x").unwrap();
        assert!(safe_operation_command.ends_with("approve-line-send 'line-op; touch /tmp/x'"));

        let non_utf8_paths = EmoPaths::from_home(std::ffi::OsString::from_vec(vec![
            b'/', b'f', b'i', b'x', b't', b'u', b'r', b'e', 0xff,
        ]));
        assert!(line_approval_command(&non_utf8_paths, "line-op-1").is_err());
        assert!(setup_retry_command(&non_utf8_paths).is_err());
        assert!(daemon_stop_command(&non_utf8_paths).is_err());

        let control_paths = EmoPaths::from_home("/fixture/control\npath");
        assert!(line_approval_command(&control_paths, "line-op-1").is_err());
        assert!(setup_retry_command(&control_paths).is_err());
        assert!(daemon_stop_command(&control_paths).is_err());
    }

    #[test]
    fn home_resolution_rejects_relative_empty_and_ambiguous_values_consistently() {
        for (cli_home, env_home) in [
            (Some(PathBuf::from("relative-home")), None),
            (Some(PathBuf::new()), None),
            (None, Some("relative-home".into())),
            (None, Some(std::ffi::OsString::new())),
            (
                Some(PathBuf::from("/fixture/explicit-home")),
                Some("relative-home".into()),
            ),
        ] {
            let error = resolve_home(cli_home, env_home).unwrap_err();
            assert_eq!(emo_api::error_code(&error), "invalid_input");
            assert_eq!(
                error.to_string(),
                format!("invalid input: {}", setup::ABSOLUTE_HOME_ERROR)
            );
        }
        let error = resolve_home(
            Some(PathBuf::from("/fixture/explicit-home")),
            Some("/fixture/other-home".into()),
        )
        .unwrap_err();
        assert_eq!(emo_api::error_code(&error), "invalid_input");
        assert_eq!(
            error.to_string(),
            format!("invalid input: {AMBIGUOUS_HOME_ERROR}")
        );
    }

    #[test]
    fn setup_and_desktop_commands_keep_their_existing_presentation() {
        assert!(!uses_shared_envelope(&Command::Setup {
            dry_run: true,
            acknowledge_project_overrides: false,
            skip_harness: Vec::new(),
            strict: false,
            config_only: false,
        }));
        assert!(!uses_shared_envelope(&Command::Doctor {
            offline: true,
            json: true,
            channel: Vec::new(),
        }));
        assert!(!uses_shared_envelope(&Command::DesktopStatus {
            connector: "wechat".into(),
        }));
        assert!(uses_shared_envelope(&Command::Status));
    }

    #[tokio::test]
    async fn held_open_stdin_fails_at_the_eof_deadline() {
        let (release, release_receiver) = std::sync::mpsc::channel::<()>();
        let result = read_text_with_deadline(Duration::from_millis(20), move || {
            let _ = release_receiver.recv();
            Ok(vec![b'x'])
        })
        .await;
        assert!(matches!(result, Err(EmoError::InvalidInput(_))));
        drop(release);
    }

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

    // --- Email auto-discovery (PR #21) ---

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

    fn approval_preview() -> emo_core::SendPreview {
        approval_preview_for("x")
    }

    fn approval_preview_for(channel: &str) -> emo_core::SendPreview {
        emo_core::SendPreview {
            channel: channel.into(),
            conversation_id: "user:private-target".into(),
            target_display: "private target".into(),
            body_size: 12,
            body_hash: "synthetic-hash".into(),
            approval_id: "synthetic-approval".into(),
            confirmation_code: "synthetic-confirmation-code".into(),
            expires_unix_ms: 1,
        }
    }

    #[test]
    fn helper_errors_keep_their_stable_codes_instead_of_becoming_invalid_input() {
        // The LINE confirmation helpers return `anyhow::Result`, but the real
        // failure is an `EmoError`. `main` renders the recovered code as
        // `emo: <code>: <prose>`, so preserving it here is what puts the
        // original code on stderr. These outcomes are runtime delivery states,
        // not usage errors, so their exit status must not be the usage code.
        for (original, code) in [
            (EmoError::DeliveryOutcomeUnknown, "delivery_outcome_unknown"),
            (
                EmoError::ChannelAuthorizationRevoked,
                "channel_authorization_revoked",
            ),
        ] {
            let recovered = into_emo_error(anyhow::Error::from(original));
            assert_eq!(emo_api::error_code(&recovered), code);
            assert_ne!(emo_api::exit_code(&recovered), 2, "exit code for {code}");
        }

        // A helper failure with no underlying `EmoError` is still an input
        // problem: it keeps the usage class unchanged.
        let plain = into_emo_error(anyhow::anyhow!("bad stdin"));
        assert!(matches!(plain, EmoError::InvalidInput(_)));
        assert_eq!(emo_api::error_code(&plain), "invalid_input");
        assert_eq!(emo_api::exit_code(&plain), 2);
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
            let mut child = ProcessCommand::new(std::env::current_exe().unwrap())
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
    fn approval_pending_cli_output_is_typed_non_success_and_not_delivered() {
        let outcome = SendOutcome::approval_pending(approval_preview());
        let mut output = Vec::new();
        let exit_code = write_send_outcome(&outcome, &mut output).unwrap();
        assert_eq!(exit_code, ExitCode::from(APPROVAL_PENDING_EXIT_CODE));

        let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["status"], "approval_pending");
        assert_eq!(value["sent"], false);
        assert_eq!(value["delivered"], false);
        assert_eq!(
            value["preview"]["confirmation_code"],
            "synthetic-confirmation-code"
        );
    }

    #[test]
    fn approval_pending_human_notice_is_truthful_and_redacted() {
        let outcome = SendOutcome::approval_pending(approval_preview());
        let notice = send_outcome_notice(&outcome).unwrap();
        assert!(notice.contains("NOT SENT"));
        for private in [
            "user:private-target",
            "private target",
            "synthetic-approval",
            "synthetic-confirmation-code",
        ] {
            assert!(!notice.contains(private));
        }
    }

    #[test]
    fn wechat_approval_preview_is_metadata_only() {
        let outcome = SendOutcome::approval_pending(approval_preview_for("wechat"));
        let mut output = Vec::new();
        assert_eq!(
            write_send_outcome(&outcome, &mut output).unwrap(),
            ExitCode::from(APPROVAL_PENDING_EXIT_CODE)
        );
        let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["preview"]["channel"], "wechat");
        assert!(!value.to_string().contains("wechat-body-canary"));
        assert!(value["preview"].get("body").is_none());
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

    #[test]
    fn confirmed_send_cli_output_remains_successful() {
        let sent = emo_core::SentRef {
            channel: "x".into(),
            conversation_id: "user:42".into(),
            message_id: "synthetic-event".into(),
            timestamp: 1,
            size: 5,
        };
        let outcome = SendOutcome::sent(sent.clone());
        let mut output = Vec::new();
        let exit_code = write_send_outcome(&outcome, &mut output).unwrap();
        assert_eq!(exit_code, ExitCode::SUCCESS);

        let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["status"], "sent");
        assert_eq!(value["sent"], serde_json::to_value(sent).unwrap());
        assert!(send_outcome_notice(&outcome).is_none());
    }

    // --- LINE owner-confirmation slice (PR #37) ---

    #[test]
    fn cli_approval_supports_x_official_wechat_whatsapp_and_wechat_kf_only() {
        assert!(supports_cli_approval("x"));
        assert!(supports_cli_approval("wechat"));
        assert!(supports_cli_approval("whatsapp"));
        assert!(supports_cli_approval("wechat-kf"));
        for channel in ["feishu", "line", "email", "wechat-desktop", "wecom"] {
            assert!(
                !supports_cli_approval(channel),
                "unexpected approval route for {channel}"
            );
        }
    }

    #[test]
    fn line_send_always_prepares_and_never_selects_direct_send() {
        let command = outgoing_send_command(
            "line".into(),
            "user:U123".into(),
            BASE64.encode(b"exact text"),
            None,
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
                None,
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
                Some("message-id".into()),
                None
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
    fn blank_desktop_target_label_is_rejected_locally() {
        assert!(validate_desktop_target_label(None).is_ok());
        for label in ["", "   ", "\u{3000}", "\t\n"] {
            assert!(
                validate_desktop_target_label(Some(label)).is_err(),
                "blank label {label:?} must be rejected before the daemon"
            );
        }
        assert!(validate_desktop_target_label(Some("Alice 张")).is_ok());
    }

    #[test]
    fn wechat_send_command_carries_the_desktop_target_label() {
        let command = outgoing_send_command(
            "wechat".into(),
            "wechat:target".into(),
            BASE64.encode(b"exact text"),
            None,
            None,
            Some("Alice 张".into()),
        )
        .unwrap();
        let DaemonCommand::SendMessage {
            desktop_target_label,
            ..
        } = command
        else {
            panic!("expected a direct send command");
        };
        assert_eq!(desktop_target_label.as_deref(), Some("Alice 张"));
    }

    #[test]
    fn non_line_send_keeps_direct_send_path() {
        let command = outgoing_send_command(
            "feishu".into(),
            "chat:123".into(),
            BASE64.encode(b"exact text"),
            Some("file.txt".into()),
            Some("message-id".into()),
            None,
        )
        .unwrap();
        assert!(matches!(command, DaemonCommand::SendMessage { .. }));
    }
}
