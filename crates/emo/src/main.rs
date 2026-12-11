mod connect;
mod daemon_ctl;
mod mcp;
mod rsi;
mod schema;
mod scripting;
mod setup;
mod ui;

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use emo_daemon::{
    DaemonConfig, EmoHome, IpcClient, disable_plugin, enable_plugin, install_plugin,
    list_installed_plugins, remove_plugin, run_daemon,
};
use emo_proto::{
    Actor, GoalBudget, GoalState, GoalStepSpec, IpcCommand, PluginConversationKind,
    ResponderPolicy, ResponderScope, Visibility,
};
use emo_store::{FactStore, SyncResourceType, SyncScope, SyncScopeMode};
use scripting::ScriptError;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "emo",
    version,
    about = "emo v2 — local-first, zero-message-storage AI messaging plane"
)]
struct Cli {
    /// Override EMO_HOME directory (defaults to $EMO_HOME or ~/.emo).
    #[arg(long, env = "EMO_HOME", global = true)]
    home: Option<PathBuf>,

    /// Emit machine-readable JSON output (supported globally across all subcommands).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the resident emo daemon in foreground (no subcommand) or manage background lifecycle.
    Daemon {
        #[command(subcommand)]
        action: Option<DaemonAction>,
    },
    /// Install or uninstall the user-scoped macOS LaunchAgent (`~/Library/LaunchAgents/io.emo.daemon.plist`).
    Service {
        #[command(subcommand)]
        action: ServiceCmd,
    },
    /// Connect and configure any installed channel plugin (generic interactive auth or credentials).
    Connect(connect::ConnectArgs),
    /// Run the stateless stdio MCP server for an AI actor.
    Mcp {
        /// Logical actor identifier enforced server-side by the daemon.
        #[arg(long, default_value = "mcp-agent")]
        actor: String,
    },
    /// Run the localhost-only (127.0.0.1), token-gated web UI.
    Ui {
        /// Local port to bind on 127.0.0.1 (0 selects an ephemeral port).
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    /// Atomically install $EMO_HOME/bin/emo, register MCP, and install SKILL.md for Claude Code / Codex / Antigravity.
    Setup {
        /// Print planned actions without modifying any files.
        #[arg(long)]
        dry_run: bool,
        /// Override target user home directory (for testing/isolation).
        #[arg(long)]
        home_dir: Option<PathBuf>,
    },
    /// Print the embedded portable AI Harness SKILL.md to stdout.
    Skill,
    /// Print machine-readable JSON describing all IpcCommands, emo batch, emo rpc, and script templates.
    Schema,
    /// Execute a JSON array or NDJSON batch of IpcCommands over one persistent Unix-socket connection.
    Batch {
        /// Path to a JSON array or NDJSON file of IpcCommand steps (reads stdin if omitted).
        #[arg(long)]
        file: Option<PathBuf>,
        /// Logical agent actor identifier enforced server-side (omit only for local human owner).
        #[arg(long)]
        actor: Option<String>,
        /// Continue executing remaining steps after a step fails.
        #[arg(long)]
        continue_on_error: bool,
    },
    /// Streaming NDJSON stdio <-> daemon Unix-socket bridge for AI custom scripts.
    Rpc {
        /// Logical agent actor identifier enforced server-side by the daemon.
        #[arg(long, default_value = "rpc-agent")]
        actor: String,
    },
    /// Stage an outbound message for explicit single-use approval (or auto-dispatch under AutoReply policy).
    Send {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        to: String,
        #[arg(long, conflicts_with = "text_stdin")]
        text: Option<String>,
        /// Read message body from stdin so bodies never enter argv or shell history.
        #[arg(long = "text-stdin", alias = "stdin")]
        text_stdin: bool,
        #[arg(long)]
        reply_to: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        ttl_ms: Option<u64>,
        /// Optional logical agent actor identifier (omit for local human owner).
        #[arg(long)]
        actor: Option<String>,
        /// Optional contact ID for cascading responder policy resolution.
        #[arg(long)]
        contact: Option<String>,
        /// Optional group ID for cascading responder policy resolution.
        #[arg(long)]
        group: Option<String>,
    },
    /// Approve (or reject) a pending outbound send once.
    Approve {
        approval_id: String,
        #[arg(long)]
        reject: bool,
        #[arg(long)]
        sha256: Option<String>,
    },
    /// Read in-memory messages or wait server-side for new arrivals.
    Recv {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        conversation: Option<String>,
        #[arg(long)]
        since: Option<u64>,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 10_000)]
        timeout_ms: u64,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// List live conversations (merges plugin chat lists with in-memory ring metadata).
    Conversations {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// List live contacts and groups from connected plugins (in-memory only, never persisted).
    Contacts {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Fetch recent message history on-demand from a conversation (in-memory only, never persisted).
    #[command(alias = "fetch")]
    History {
        #[arg(long)]
        channel: String,
        #[arg(long, alias = "to")]
        conversation: String,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Show concise daemon, channel, responder, and zero-disk readiness status.
    Status,
    /// List connected and installed channel plugins with readiness status.
    Channels,
    /// List send approval queue and statuses (metadata only, zero body leaks).
    Approvals {
        #[arg(long)]
        pending_only: bool,
    },
    /// Inspect or update opt-in conversation/contact loading scopes (metadata only).
    Scope {
        #[command(subcommand)]
        action: ScopeCmd,
    },
    /// Manage Stage 2 collaboration sessions and AI-to-AI handoffs.
    Session {
        #[command(subcommand)]
        action: SessionCmd,
    },
    /// Curate the multi-channel managed platform roster and initiate AI conversation takeovers.
    Roster {
        #[command(subcommand)]
        action: RosterCmd,
    },
    /// Manage Stage 3 autonomous goals, step routing, and circuit breaker.
    Goal {
        #[command(subcommand)]
        action: GoalCmd,
    },
    /// Register and inspect live AI actors for Stage 3 autonomous routing.
    Actor {
        #[command(subcommand)]
        action: ActorCmd,
    },
    /// Configure two-level cascading AI Responder rules (Global & per-Conversation/Contact/Group overrides).
    Responder {
        #[command(subcommand)]
        action: ResponderCmd,
    },
    /// Manage out-of-process channel plugins.
    Plugin {
        #[command(subcommand)]
        action: PluginCmd,
    },
    /// Discover and invoke plugin-declared platform-unique extension actions.
    Action {
        #[command(subcommand)]
        action: ActionCmd,
    },
    /// Continuous RSI self-measurement engine and budget gate (`emo rsi bench`).
    Rsi {
        #[command(subcommand)]
        action: RsiCmd,
    },
    /// Generate an ephemeral in-memory X25519 E2EE mobile pairing URI and terminal QR code.
    Pair {
        /// Desktop endpoint advertised to the mobile app (default: active listener or wss://127.0.0.1:8787).
        #[arg(long)]
        endpoint: Option<String>,
        /// Optional TLS relay endpoint (`wss://` or `https://`).
        #[arg(long)]
        relay: Option<String>,
        /// Optional human-readable desktop host label displayed on mobile.
        #[arg(long)]
        name: Option<String>,
        /// One-time pairing code TTL in seconds (30..=900, default: 300).
        #[arg(long, default_value_t = 300)]
        ttl_secs: u64,
        /// Opt-in: start the daemon's live E2EE mobile TCP listener before generating the pairing URI.
        #[arg(long)]
        listen: bool,
        /// TCP bind address for `--listen` (e.g. `127.0.0.1:0` or `0.0.0.0:8787`).
        #[arg(long)]
        bind: Option<String>,
        /// Stop the active opt-in mobile E2EE TCP listener and close all mobile sessions.
        #[arg(long, conflicts_with = "listen")]
        stop: bool,
    },
    /// Inspect EMO_HOME permissions, facts.db schema, plugins, and daemon health.
    Doctor,
}

#[derive(Subcommand)]
enum ScopeCmd {
    /// Read current opt-in loading scopes (`conversations`, `contacts`, or both).
    Get {
        #[arg(long)]
        resource: Option<String>,
    },
    /// Set a channel's opt-in loading scope (`selected` or `all`).
    Set {
        /// Resource type: `conversations` or `contacts`.
        #[arg(long)]
        resource: String,
        #[arg(long)]
        channel: String,
        /// Mode: `selected` or `all`.
        #[arg(long)]
        mode: String,
        /// Selected opaque IDs (repeatable or comma-separated).
        #[arg(long = "id", value_delimiter = ',')]
        ids: Vec<String>,
    },
}

#[derive(Subcommand)]
enum RsiCmd {
    /// Run the self-contained 5-dimension RSI benchmark in a fresh temp EMO_HOME.
    Bench(rsi::RsiBenchArgs),
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Start emo daemon detached in the background and wait until the Unix socket is ready.
    Start {
        /// Maximum time in milliseconds to wait for socket readiness.
        #[arg(long, default_value_t = 5_000)]
        timeout_ms: u64,
    },
    /// Gracefully stop the background emo daemon.
    Stop {
        /// Maximum time in milliseconds to wait for clean exit.
        #[arg(long, default_value_t = 5_000)]
        timeout_ms: u64,
    },
    /// Report daemon running/stopped state, PID, uptime, RSS, and connected channels.
    Status,
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Write ~/Library/LaunchAgents/io.emo.daemon.plist (strictly inside user home).
    Install {
        /// Print planned plist path and content without writing to disk.
        #[arg(long)]
        dry_run: bool,
        /// Override target user home directory (for testing/isolation).
        #[arg(long)]
        home_dir: Option<PathBuf>,
    },
    /// Remove ~/Library/LaunchAgents/io.emo.daemon.plist.
    Uninstall {
        /// Print planned action without removing files.
        #[arg(long)]
        dry_run: bool,
        /// Override target user home directory (for testing/isolation).
        #[arg(long)]
        home_dir: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum VisibilityArg {
    SourceBody,
    HandoffPayload,
    Metadata,
}

impl From<VisibilityArg> for Visibility {
    fn from(v: VisibilityArg) -> Self {
        match v {
            VisibilityArg::SourceBody => Visibility::SourceBody,
            VisibilityArg::HandoffPayload => Visibility::HandoffPayload,
            VisibilityArg::Metadata => Visibility::Metadata,
        }
    }
}

#[derive(Subcommand)]
enum SessionCmd {
    Create {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        conversation: String,
        #[arg(long)]
        assign: Option<String>,
        #[arg(long, value_enum)]
        visibility: Option<VisibilityArg>,
    },
    List,
    Assign {
        session_id: String,
        #[arg(long)]
        actor: String,
        #[arg(long, value_enum, default_value_t = VisibilityArg::SourceBody)]
        visibility: VisibilityArg,
    },
    Handoff {
        session_id: String,
        #[arg(long)]
        to: String,
        #[arg(long, value_enum)]
        visibility: Option<VisibilityArg>,
        #[arg(long)]
        revision: Option<u64>,
        #[arg(long)]
        note: Option<String>,
    },
    Resolve {
        session_id: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ConversationKindArg {
    Direct,
    Group,
    Channel,
}

impl From<ConversationKindArg> for PluginConversationKind {
    fn from(k: ConversationKindArg) -> Self {
        match k {
            ConversationKindArg::Direct => PluginConversationKind::Direct,
            ConversationKindArg::Group => PluginConversationKind::Group,
            ConversationKindArg::Channel => PluginConversationKind::Channel,
        }
    }
}

#[derive(Subcommand)]
enum RosterCmd {
    /// List conversations in the managed emo roster (owner-curated + auto-surfaced AI takeovers).
    List {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        group_tag: Option<String>,
        #[arg(long)]
        ai_only: bool,
    },
    /// Curate (pin) a friend, group, or friend-group from any channel into the managed emo roster.
    Add {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        conversation: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, value_enum)]
        kind: Option<ConversationKindArg>,
        #[arg(long)]
        owner_name: Option<String>,
        #[arg(long)]
        group_tag: Option<String>,
    },
    /// Remove (unpin) a curated conversation from the roster (stays surfaced if under active AI takeover).
    Remove {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        conversation: String,
    },
    /// Assign an AI actor to take over any conversation (auto-surfaces uncurated chats into the roster).
    Takeover {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        conversation: String,
        #[arg(long)]
        actor: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, value_enum)]
        kind: Option<ConversationKindArg>,
        #[arg(long)]
        owner_name: Option<String>,
        #[arg(long, value_enum)]
        visibility: Option<VisibilityArg>,
    },
}

#[derive(Subcommand)]
enum PluginCmd {
    List,
    Install { path: PathBuf },
    Enable { id: String },
    Disable { id: String },
    Remove { id: String },
}

#[derive(Subcommand)]
enum ActionCmd {
    /// List plugin-declared extension actions.
    List {
        #[arg(long)]
        channel: Option<String>,
    },
    /// Invoke a plugin-declared extension action.
    Invoke {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        action: String,
        /// JSON object of action parameters.
        #[arg(long, default_value = "{}")]
        params_json: String,
        /// Explicitly confirm execution of an action that declares `requires_approval: true`.
        #[arg(long)]
        approve: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum GoalStateArg {
    Pending,
    Running,
    AwaitingApproval,
    Completed,
    CircuitBroken,
    Canceled,
}

impl From<GoalStateArg> for GoalState {
    fn from(s: GoalStateArg) -> Self {
        match s {
            GoalStateArg::Pending => GoalState::Pending,
            GoalStateArg::Running => GoalState::Running,
            GoalStateArg::AwaitingApproval => GoalState::AwaitingApproval,
            GoalStateArg::Completed => GoalState::Completed,
            GoalStateArg::CircuitBroken => GoalState::CircuitBroken,
            GoalStateArg::Canceled => GoalState::Canceled,
        }
    }
}

#[derive(Subcommand)]
enum GoalCmd {
    /// Create a goal with a step dependency graph and execution budget.
    Create {
        #[arg(long)]
        description: String,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        target: Option<String>,
        /// JSON array of GoalStepSpec objects.
        #[arg(long)]
        steps_json: String,
        #[arg(long, default_value_t = 16)]
        max_steps: u32,
        #[arg(long, default_value_t = 2)]
        max_retries: u32,
        #[arg(long, default_value_t = 300_000)]
        timeout_ms: u64,
        /// Immediately dispatch ready steps after creating the goal.
        #[arg(long)]
        dispatch: bool,
    },
    /// List goals (metadata, step routing, receipts, circuit-breaker status).
    List {
        #[arg(long, value_enum)]
        state: Option<GoalStateArg>,
    },
    /// Show detailed status for a single goal.
    Show { goal_id: String },
    /// Dispatch ready steps of a goal via the autonomous routing engine.
    Dispatch { goal_id: String },
    /// Autonomously advance a Goal DAG in topological order (halting at explicit human approval gates).
    #[command(alias = "advance")]
    Run { goal_id: String },
    /// Cancel a goal and zeroize its in-memory payloads.
    Cancel { goal_id: String },
}

#[derive(Subcommand)]
enum ActorCmd {
    /// Register or heartbeat an AI actor with capability tags and latency.
    Register {
        #[arg(long)]
        actor: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long = "capability", value_delimiter = ',')]
        capabilities: Vec<String>,
        #[arg(long = "channel", value_delimiter = ',')]
        channels: Vec<String>,
        #[arg(long)]
        latency_ms: Option<u32>,
        #[arg(long)]
        max_concurrency: Option<u32>,
        #[arg(long)]
        ttl_ms: Option<u64>,
        #[arg(long)]
        unavailable: bool,
    },
    /// List registered AI actors and their live availability.
    List,
}

#[derive(Clone, Copy, ValueEnum)]
enum ResponderPolicyArg {
    #[value(name = "require-approval", alias = "require_approval")]
    RequireApproval,
    #[value(name = "auto-reply", alias = "auto_reply")]
    AutoReply,
    #[value(name = "manual-only", alias = "manual_only")]
    ManualOnly,
}

impl From<ResponderPolicyArg> for ResponderPolicy {
    fn from(p: ResponderPolicyArg) -> Self {
        match p {
            ResponderPolicyArg::RequireApproval => ResponderPolicy::RequireApproval,
            ResponderPolicyArg::AutoReply => ResponderPolicy::AutoReply,
            ResponderPolicyArg::ManualOnly => ResponderPolicy::ManualOnly,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ResponderScopeArg {
    Conversation,
    Contact,
    Group,
}

impl From<ResponderScopeArg> for ResponderScope {
    fn from(s: ResponderScopeArg) -> Self {
        match s {
            ResponderScopeArg::Conversation => ResponderScope::Conversation,
            ResponderScopeArg::Contact => ResponderScope::Contact,
            ResponderScopeArg::Group => ResponderScope::Group,
        }
    }
}

#[derive(Subcommand)]
enum ResponderCmd {
    /// Resolve the effective AI responder for a target (Conversation > Group/Contact > Global).
    Get {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        conversation: Option<String>,
        #[arg(long)]
        contact: Option<String>,
        #[arg(long)]
        group: Option<String>,
    },
    /// Configure the global default AI responder harness, model, and reply policy.
    SetGlobal {
        #[arg(long)]
        harness: String,
        #[arg(long, default_value = "")]
        model: String,
        #[arg(long, value_enum, default_value_t = ResponderPolicyArg::RequireApproval)]
        policy: ResponderPolicyArg,
        #[arg(long)]
        max_turns: Option<u32>,
    },
    /// Configure a per-conversation, per-contact, or per-group AI responder override.
    SetTarget {
        #[arg(long, value_enum)]
        scope: ResponderScopeArg,
        #[arg(long)]
        channel: String,
        #[arg(long)]
        target: String,
        #[arg(long)]
        harness: String,
        #[arg(long, default_value = "")]
        model: String,
        #[arg(long, value_enum, default_value_t = ResponderPolicyArg::RequireApproval)]
        policy: ResponderPolicyArg,
        #[arg(long)]
        max_turns: Option<u32>,
    },
    /// Remove a per-target AI responder override so it inherits the global default.
    ClearTarget {
        #[arg(long, value_enum)]
        scope: ResponderScopeArg,
        #[arg(long)]
        channel: String,
        #[arg(long)]
        target: String,
    },
    /// List configured AI responder rules (global and per-target overrides).
    List {
        #[arg(long)]
        channel: Option<String>,
    },
    /// Inspect recent metadata-only inbound routing and anti-loop circuit-breaker events.
    Events {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        conversation: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
}

fn main() -> ExitCode {
    // Parse CLI synchronously first so `emo --version` / `--help` / `skill` / `schema` never spawn tokio.
    let cli = Cli::parse();
    let global_json = cli.json;
    let home = EmoHome::resolve(cli.home);

    let result: Result<(), ScriptError> = match cli.command {
        Commands::Skill => {
            print!("{}", setup::EMBEDDED_SKILL_MD);
            Ok(())
        }
        Commands::Schema => print_json(&schema::build_schema()),
        Commands::Setup { dry_run, home_dir } => setup::run_setup(&home, home_dir, dry_run)
            .map_err(|msg| ScriptError::new("setup_error", msg, 1))
            .and_then(|report| print_json(&json!(report))),
        Commands::Service { action } => match action {
            ServiceCmd::Install { dry_run, home_dir } => {
                daemon_ctl::service_install(&home, home_dir, dry_run)
                    .and_then(|val| print_json(&val))
            }
            ServiceCmd::Uninstall { dry_run, home_dir } => {
                daemon_ctl::service_uninstall(home_dir, dry_run).and_then(|val| print_json(&val))
            }
        },
        Commands::Plugin {
            action: PluginCmd::Install { path },
        } => install_plugin(&home, &path)
            .map_err(ScriptError::from_daemon)
            .and_then(|info| print_json(&json!({ "installed": info }))),
        other => {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!(
                        "{}",
                        json!({
                            "ok": false,
                            "error_code": "runtime_error",
                            "error": format!("failed to start async runtime: {e}")
                        })
                    );
                    return ExitCode::FAILURE;
                }
            };
            rt.block_on(run_async(home, other, global_json))
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if !err.already_printed {
                let (reason, next_action) = scripting::error_guidance(&err.code, &err.message);
                eprintln!(
                    "{}",
                    json!({
                        "ok": false,
                        "error_code": err.code,
                        "error": err.message,
                        "reason": reason,
                        "next_action": next_action
                    })
                );
            }
            ExitCode::from(err.exit_code)
        }
    }
}

async fn run_async(home: EmoHome, cmd: Commands, global_json: bool) -> Result<(), ScriptError> {
    match cmd {
        Commands::Daemon { action } => match action {
            None => {
                let _ = tracing_subscriber::fmt()
                    .with_writer(std::io::stderr)
                    .with_max_level(tracing::Level::INFO)
                    .try_init();
                run_daemon(DaemonConfig { home })
                    .await
                    .map_err(ScriptError::from_daemon)
            }
            Some(DaemonAction::Start { timeout_ms }) => {
                let data = daemon_ctl::daemon_start(&home, timeout_ms).await?;
                print_json(&data)
            }
            Some(DaemonAction::Stop { timeout_ms }) => {
                let data = daemon_ctl::daemon_stop(&home, timeout_ms).await?;
                print_json(&data)
            }
            Some(DaemonAction::Status) => {
                let data = daemon_ctl::daemon_status(&home).await?;
                print_json(&data)
            }
        },
        Commands::Connect(args) => {
            let data = connect::run_connect(&home, args).await?;
            print_json(&data)
        }
        Commands::Mcp { actor } => {
            let validated = scripting::validate_agent_actor_id(&actor)?;
            mcp::run_mcp(home, validated.id)
                .await
                .map_err(|msg| ScriptError::new("mcp_error", msg, 1))
        }
        Commands::Ui { port } => ui::run_ui(home, port)
            .await
            .map_err(|msg| ScriptError::new("ui_error", msg, 1)),
        Commands::Batch {
            file,
            actor,
            continue_on_error,
        } => scripting::run_batch(home, file, actor, continue_on_error).await,
        Commands::Rpc { actor } => scripting::run_rpc(home, actor).await,
        Commands::Send {
            channel,
            to,
            text,
            text_stdin,
            reply_to,
            session,
            ttl_ms,
            actor,
            contact,
            group,
        } => {
            let body = if text_stdin {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf).map_err(|e| {
                    ScriptError::new("io_error", format!("failed to read stdin: {e}"), 1)
                })?;
                buf.trim_end_matches(['\r', '\n']).to_string()
            } else {
                text.ok_or_else(|| {
                    ScriptError::new(
                        "invalid_input",
                        "either --text or --text-stdin is required",
                        2,
                    )
                })?
            };
            let caller = match actor {
                Some(id) => scripting::validate_agent_actor_id(&id)?,
                None => Actor::human(),
            };
            let client = IpcClient::new(home, caller);
            let data = client
                .call(IpcCommand::PrepareSend {
                    channel,
                    target: to,
                    text: body,
                    reply_to,
                    session_id: session,
                    ttl_ms,
                    contact_id: contact,
                    group_id: group,
                })
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Approve {
            approval_id,
            reject,
            sha256,
        } => {
            let client = IpcClient::new(home, Actor::human());
            let command = if reject {
                IpcCommand::RejectSend { approval_id }
            } else {
                IpcCommand::ApproveSend {
                    approval_id,
                    expected_body_sha256: sha256,
                }
            };
            let data = client
                .call(command)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Recv {
            channel,
            conversation,
            since,
            wait,
            timeout_ms,
            limit,
        } => {
            let client = IpcClient::new(home, Actor::human());
            let command = if wait {
                IpcCommand::WaitMessages {
                    channel,
                    conversation_id: conversation,
                    since_seq: since.unwrap_or(0),
                    timeout_ms,
                    limit,
                }
            } else {
                IpcCommand::ReadMessages {
                    channel,
                    conversation_id: conversation,
                    since_seq: since,
                    limit,
                }
            };
            let data = client
                .call(command)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Conversations { channel, limit } => {
            let client = IpcClient::new(home, Actor::human());
            let mut data = client
                .call(IpcCommand::ListConversations { channel })
                .await
                .map_err(ScriptError::from_daemon)?;
            if let Some(lim) = limit
                && let Some(arr) = data.get_mut("conversations").and_then(Value::as_array_mut)
            {
                arr.truncate(lim);
            }
            print_json(&data)
        }
        Commands::Contacts {
            channel,
            query,
            limit,
        } => {
            let client = IpcClient::new(home, Actor::human());
            let data = client
                .call(IpcCommand::ListContacts {
                    channel,
                    query,
                    limit,
                })
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::History {
            channel,
            conversation,
            limit,
        } => {
            let client = IpcClient::new(home, Actor::human());
            let data = client
                .call(IpcCommand::FetchMessages {
                    channel,
                    conversation_id: conversation,
                    limit,
                })
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Status => {
            let db_path = home.facts_db_path();
            let facts_db_exists = db_path.exists();
            let installed_plugins = list_installed_plugins(&home)
                .map(|p| {
                    p.into_iter()
                        .map(|x| x.manifest.channel_id)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let client = IpcClient::new(home.clone(), Actor::human());
            let daemon_info = client.call(IpcCommand::Doctor).await.ok();
            let daemon_running = daemon_info.is_some();
            let (channels, pending_approvals, active_goals, default_responder) = if daemon_running {
                let ch = client
                    .call(IpcCommand::ListChannels)
                    .await
                    .ok()
                    .and_then(|v| v.get("channels").cloned())
                    .unwrap_or_else(|| json!([]));
                let apr = client
                    .call(IpcCommand::ListApprovals { pending_only: true })
                    .await
                    .ok()
                    .and_then(|v| {
                        v.get("approvals")
                            .and_then(Value::as_array)
                            .map(|a| a.len())
                    })
                    .unwrap_or(0);
                let gl = client
                    .call(IpcCommand::ListGoals { state: None })
                    .await
                    .ok()
                    .and_then(|v| v.get("goals").and_then(Value::as_array).map(|a| a.len()))
                    .unwrap_or(0);
                let resp = client
                    .call(IpcCommand::ResponderGet {
                        channel: None,
                        conversation_id: None,
                        contact_id: None,
                        group_id: None,
                    })
                    .await
                    .ok();
                (ch, apr, gl, resp)
            } else {
                (json!([]), 0, 0, None)
            };
            let connected_channels = channels
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter(|c| c.get("connected").and_then(Value::as_bool).unwrap_or(true))
                        .count()
                })
                .unwrap_or(0);
            print_json(&json!({
                "ok": true,
                "version": env!("CARGO_PKG_VERSION"),
                "home": home.root().display().to_string(),
                "daemon_running": daemon_running,
                "facts_db_exists": facts_db_exists,
                "zero_disk_body_policy": true,
                "installed_plugins": installed_plugins,
                "connected_channels": connected_channels,
                "channels": channels,
                "pending_approvals": pending_approvals,
                "active_goals": active_goals,
                "default_responder": default_responder,
                "daemon": daemon_info
            }))
        }
        Commands::Channels => {
            let client = IpcClient::new(home, Actor::human());
            let data = client
                .call(IpcCommand::ListChannels)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Approvals { pending_only } => {
            let client = IpcClient::new(home, Actor::human());
            let data = client
                .call(IpcCommand::ListApprovals { pending_only })
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Scope { action } => {
            let db_path = home.facts_db_path();
            match action {
                ScopeCmd::Get { resource } => {
                    if !db_path.exists() {
                        return print_json(&json!({ "conversations": [], "contacts": [] }));
                    }
                    let store = FactStore::open_read_only(&db_path)
                        .map_err(|e| ScriptError::new("store_error", e.to_string(), 1))?;
                    match resource.as_deref() {
                        Some("conversations") => {
                            let scopes = store
                                .load_sync_scopes(Some(SyncResourceType::Conversations))
                                .map_err(|e| ScriptError::new("store_error", e.to_string(), 1))?;
                            print_json(&json!({ "resource": "conversations", "scopes": scopes }))
                        }
                        Some("contacts") => {
                            let scopes = store
                                .load_sync_scopes(Some(SyncResourceType::Contacts))
                                .map_err(|e| {
                                ScriptError::new("store_error", e.to_string(), 1)
                            })?;
                            print_json(&json!({ "resource": "contacts", "scopes": scopes }))
                        }
                        None => {
                            let conversations = store
                                .load_sync_scopes(Some(SyncResourceType::Conversations))
                                .map_err(|e| ScriptError::new("store_error", e.to_string(), 1))?;
                            let contacts = store
                                .load_sync_scopes(Some(SyncResourceType::Contacts))
                                .map_err(|e| ScriptError::new("store_error", e.to_string(), 1))?;
                            print_json(&json!({
                                "conversations": conversations,
                                "contacts": contacts
                            }))
                        }
                        Some(other) => Err(ScriptError::new(
                            "invalid_input",
                            format!(
                                "invalid --resource `{other}`; expected `conversations` or `contacts`"
                            ),
                            2,
                        )),
                    }
                }
                ScopeCmd::Set {
                    resource,
                    channel,
                    mode,
                    ids,
                } => {
                    let rt = SyncResourceType::parse(&resource).ok_or_else(|| {
                        ScriptError::new(
                            "invalid_input",
                            format!("invalid --resource `{resource}`; expected `conversations` or `contacts`"),
                            2,
                        )
                    })?;
                    let parsed_mode = SyncScopeMode::parse(&mode).ok_or_else(|| {
                        ScriptError::new(
                            "invalid_input",
                            format!("invalid --mode `{mode}`; expected `selected` or `all`"),
                            2,
                        )
                    })?;
                    home.ensure_private_dirs()
                        .map_err(ScriptError::from_daemon)?;
                    let store = FactStore::open(&db_path)
                        .map_err(|e| ScriptError::new("store_error", e.to_string(), 1))?;
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    let scope = SyncScope {
                        resource_type: rt,
                        channel,
                        mode: parsed_mode,
                        selected_ids: ids,
                        updated_at_ms: now_ms,
                    };
                    store
                        .upsert_sync_scope(&scope)
                        .map_err(|e| ScriptError::new("store_error", e.to_string(), 1))?;
                    print_json(&json!({ "ok": true, "scope": scope }))
                }
            }
        }
        Commands::Session { action } => {
            let client = IpcClient::new(home, Actor::human());
            let command = match action {
                SessionCmd::Create {
                    channel,
                    conversation,
                    assign,
                    visibility,
                } => IpcCommand::CreateSession {
                    channel,
                    conversation_id: conversation,
                    assigned_actor: assign,
                    assigned_visibility: visibility.map(Into::into),
                },
                SessionCmd::List => IpcCommand::ListSessions,
                SessionCmd::Assign {
                    session_id,
                    actor,
                    visibility,
                } => IpcCommand::AssignSession {
                    session_id,
                    actor_id: actor,
                    visibility: visibility.into(),
                },
                SessionCmd::Handoff {
                    session_id,
                    to,
                    visibility,
                    revision,
                    note,
                } => IpcCommand::HandoffSession {
                    session_id,
                    to_actor: to,
                    target_visibility: visibility.map(Into::into),
                    expected_revision: revision,
                    note,
                },
                SessionCmd::Resolve { session_id } => IpcCommand::ResolveSession { session_id },
            };
            let data = client
                .call(command)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Roster { action } => {
            let client = IpcClient::new(home, Actor::human());
            let command = match action {
                RosterCmd::List {
                    channel,
                    group_tag,
                    ai_only,
                } => IpcCommand::ListRoster {
                    channel,
                    group_tag,
                    ai_only,
                },
                RosterCmd::Add {
                    channel,
                    conversation,
                    title,
                    kind,
                    owner_name,
                    group_tag,
                } => IpcCommand::PinRosterEntry {
                    channel,
                    conversation_id: conversation,
                    title,
                    kind: kind.map(Into::into),
                    owner_name,
                    group_tag,
                },
                RosterCmd::Remove {
                    channel,
                    conversation,
                } => IpcCommand::UnpinRosterEntry {
                    channel,
                    conversation_id: conversation,
                },
                RosterCmd::Takeover {
                    channel,
                    conversation,
                    actor,
                    title,
                    kind,
                    owner_name,
                    visibility,
                } => IpcCommand::TakeoverConversation {
                    channel,
                    conversation_id: conversation,
                    title,
                    kind: kind.map(Into::into),
                    owner_name,
                    actor_id: Some(actor),
                    visibility: visibility.map(Into::into),
                },
            };
            let data = client
                .call(command)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Goal { action } => {
            let client = IpcClient::new(home, Actor::human());
            let command = match action {
                GoalCmd::Create {
                    description,
                    channel,
                    target,
                    steps_json,
                    max_steps,
                    max_retries,
                    timeout_ms,
                    dispatch,
                } => {
                    let steps: Vec<GoalStepSpec> =
                        serde_json::from_str(&steps_json).map_err(|e| {
                            ScriptError::new(
                                "invalid_input",
                                format!("invalid --steps-json: {e}"),
                                2,
                            )
                        })?;
                    IpcCommand::CreateGoal {
                        description,
                        channel,
                        target,
                        steps,
                        budget: Some(GoalBudget {
                            max_steps,
                            max_retries,
                            timeout_ms,
                        }),
                        auto_dispatch: dispatch,
                    }
                }
                GoalCmd::List { state } => IpcCommand::ListGoals {
                    state: state.map(Into::into),
                },
                GoalCmd::Show { goal_id } => IpcCommand::GetGoal { goal_id },
                GoalCmd::Dispatch { goal_id } => IpcCommand::DispatchGoal { goal_id },
                GoalCmd::Run { goal_id } => IpcCommand::RunGoal { goal_id },
                GoalCmd::Cancel { goal_id } => IpcCommand::CancelGoal { goal_id },
            };
            let data = client
                .call(command)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Actor { action } => {
            let client = IpcClient::new(home, Actor::human());
            let command = match action {
                ActorCmd::Register {
                    actor,
                    display_name,
                    capabilities,
                    channels,
                    latency_ms,
                    max_concurrency,
                    ttl_ms,
                    unavailable,
                } => IpcCommand::RegisterActor {
                    actor_id: Some(actor),
                    display_name,
                    capabilities,
                    channels,
                    latency_ms,
                    max_concurrency,
                    available: Some(!unavailable),
                    ttl_ms,
                },
                ActorCmd::List => IpcCommand::ListActors,
            };
            let data = client
                .call(command)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Responder { action } => {
            let client = IpcClient::new(home, Actor::human());
            let command = match action {
                ResponderCmd::Get {
                    channel,
                    conversation,
                    contact,
                    group,
                } => IpcCommand::ResponderGet {
                    channel,
                    conversation_id: conversation,
                    contact_id: contact,
                    group_id: group,
                },
                ResponderCmd::SetGlobal {
                    harness,
                    model,
                    policy,
                    max_turns,
                } => IpcCommand::ResponderSetGlobal {
                    harness,
                    model,
                    policy: policy.into(),
                    max_auto_turns_per_min: max_turns,
                },
                ResponderCmd::SetTarget {
                    scope,
                    channel,
                    target,
                    harness,
                    model,
                    policy,
                    max_turns,
                } => IpcCommand::ResponderSetTarget {
                    scope: scope.into(),
                    channel,
                    target_id: target,
                    harness,
                    model,
                    policy: policy.into(),
                    max_auto_turns_per_min: max_turns,
                },
                ResponderCmd::ClearTarget {
                    scope,
                    channel,
                    target,
                } => IpcCommand::ResponderClearTarget {
                    scope: scope.into(),
                    channel,
                    target_id: target,
                },
                ResponderCmd::List { channel } => IpcCommand::ResponderList { channel },
                ResponderCmd::Events {
                    channel,
                    conversation,
                    limit,
                } => IpcCommand::ResponderEvents {
                    channel,
                    conversation_id: conversation,
                    limit,
                },
            };
            let data = client
                .call(command)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Plugin { action } => match action {
            PluginCmd::List => {
                let client = IpcClient::new(home.clone(), Actor::human());
                if let Ok(data) = client.call(IpcCommand::ListPlugins).await {
                    return print_json(&data);
                }
                let installed = list_installed_plugins(&home).map_err(ScriptError::from_daemon)?;
                let plugins: Vec<Value> = installed
                    .into_iter()
                    .map(|p| {
                        json!({
                            "id": p.manifest.id,
                            "channel_id": p.manifest.channel_id,
                            "display_name": p.manifest.display_name,
                            "version": p.manifest.version,
                            "enabled": p.enabled,
                            "connected": false,
                            "capabilities": p.manifest.capabilities
                        })
                    })
                    .collect();
                print_json(&json!({ "plugins": plugins }))
            }
            PluginCmd::Enable { id } => {
                let info = enable_plugin(&home, &id).map_err(ScriptError::from_daemon)?;
                let client = IpcClient::new(home, Actor::human());
                let reloaded = client.call(IpcCommand::ReloadPlugins).await.is_ok();
                print_json(&json!({ "plugin": info, "daemon_reloaded": reloaded }))
            }
            PluginCmd::Disable { id } => {
                let info = disable_plugin(&home, &id).map_err(ScriptError::from_daemon)?;
                let client = IpcClient::new(home, Actor::human());
                let reloaded = client.call(IpcCommand::ReloadPlugins).await.is_ok();
                print_json(&json!({ "plugin": info, "daemon_reloaded": reloaded }))
            }
            PluginCmd::Remove { id } => {
                remove_plugin(&home, &id).map_err(ScriptError::from_daemon)?;
                let client = IpcClient::new(home, Actor::human());
                let reloaded = client.call(IpcCommand::ReloadPlugins).await.is_ok();
                print_json(&json!({ "removed": id, "daemon_reloaded": reloaded }))
            }
            PluginCmd::Install { .. } => unreachable!(),
        },
        Commands::Action { action } => {
            let client = IpcClient::new(home, Actor::human());
            let command = match action {
                ActionCmd::List { channel } => IpcCommand::ListPluginActions { channel },
                ActionCmd::Invoke {
                    channel,
                    action,
                    params_json,
                    approve,
                } => {
                    let params: Value = serde_json::from_str(&params_json).map_err(|e| {
                        ScriptError::new("invalid_input", format!("invalid --params-json: {e}"), 2)
                    })?;
                    IpcCommand::InvokePluginAction {
                        channel,
                        action,
                        params,
                        approved: approve,
                    }
                }
            };
            let data = client
                .call(command)
                .await
                .map_err(ScriptError::from_daemon)?;
            print_json(&data)
        }
        Commands::Rsi { action } => match action {
            RsiCmd::Bench(args) => rsi::run_rsi_bench(args).await,
        },
        Commands::Pair {
            endpoint,
            relay,
            name,
            ttl_secs,
            listen,
            bind,
            stop,
        } => {
            let as_json = global_json;
            let client = IpcClient::new(home, Actor::human());
            if stop {
                let data = client
                    .call(IpcCommand::PairStopListener)
                    .await
                    .map_err(ScriptError::from_daemon)?;
                if as_json {
                    return print_json(&data);
                }
                let stopped = data["stopped"].as_bool().unwrap_or(false);
                if stopped {
                    println!("Stopped opt-in mobile E2EE listener.");
                } else {
                    println!("Mobile E2EE listener was not running.");
                }
                return Ok(());
            }
            if listen || bind.is_some() {
                let _ = client
                    .call(IpcCommand::PairStartListener { bind })
                    .await
                    .map_err(ScriptError::from_daemon)?;
            }
            let data = client
                .call(IpcCommand::PairCreate {
                    endpoint,
                    relay,
                    device_name: name,
                    ttl_ms: Some(ttl_secs.saturating_mul(1_000)),
                })
                .await
                .map_err(ScriptError::from_daemon)?;
            if as_json {
                print_json(&data)
            } else {
                let uri = data["uri"].as_str().unwrap_or("");
                let fp = data["key_fingerprint"].as_str().unwrap_or("");
                let ep = data["endpoint"].as_str().unwrap_or("");
                let ttl_s = data["ttl_ms"].as_u64().unwrap_or(300_000) / 1000;
                let qr = data["qr_terminal"].as_str().unwrap_or("");
                let listening = data["listening"].as_bool().unwrap_or(false);
                println!("emo Mobile E2EE Pairing (in-memory only, expires in {ttl_s}s)");
                println!("Endpoint:    {ep}");
                if listening && let Some(bound) = data["bound_addr"].as_str() {
                    println!("Listening:   {bound} (opt-in E2EE TCP active)");
                }
                println!("Fingerprint: {fp}");
                println!();
                print!("{qr}");
                println!();
                println!("URI: {uri}");
                Ok(())
            }
        }
        Commands::Doctor => {
            let db_path = home.facts_db_path();
            let schema_ok = if db_path.exists() {
                FactStore::open_read_only(&db_path)
                    .and_then(|s| s.schema_tables())
                    .map(|t| !t.is_empty())
                    .unwrap_or(false)
            } else {
                false
            };
            let installed_plugins = list_installed_plugins(&home).map(|p| p.len()).unwrap_or(0);
            let client = IpcClient::new(home.clone(), Actor::human());
            let daemon = client.call(IpcCommand::Doctor).await.ok();
            print_json(&json!({
                "version": env!("CARGO_PKG_VERSION"),
                "home": home.root().display().to_string(),
                "facts_db_exists": db_path.exists(),
                "facts_db_schema_ok": schema_ok,
                "installed_plugins": installed_plugins,
                "daemon_running": daemon.is_some(),
                "daemon": daemon
            }))
        }
        Commands::Skill | Commands::Schema | Commands::Setup { .. } | Commands::Service { .. } => {
            unreachable!()
        }
    }
}

fn print_json(value: &Value) -> Result<(), ScriptError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| ScriptError::new("serialize_error", e.to_string(), 1))?;
    println!("{text}");
    Ok(())
}
