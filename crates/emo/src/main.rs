mod mcp;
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
use emo_proto::{Actor, GoalBudget, GoalState, GoalStepSpec, IpcCommand, Visibility};
use emo_store::FactStore;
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

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the resident emo daemon (private Unix socket + plugin host).
    Daemon,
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
    /// Atomically install $EMO_HOME/bin/emo and register Claude Code / Codex / Antigravity.
    Setup {
        /// Print planned actions without modifying any files.
        #[arg(long)]
        dry_run: bool,
        /// Override target user home directory (for testing/isolation).
        #[arg(long)]
        home_dir: Option<PathBuf>,
    },
    /// Stage an outbound message for explicit single-use approval.
    Send {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        to: String,
        #[arg(long, conflicts_with = "stdin")]
        text: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        reply_to: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        ttl_ms: Option<u64>,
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
    /// Manage Stage 2 collaboration sessions and AI-to-AI handoffs.
    Session {
        #[command(subcommand)]
        action: SessionCmd,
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
    /// Manage out-of-process channel plugins.
    Plugin {
        #[command(subcommand)]
        action: PluginCmd,
    },
    /// Inspect EMO_HOME permissions, facts.db schema, plugins, and daemon health.
    Doctor,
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

#[derive(Subcommand)]
enum PluginCmd {
    List,
    Install { path: PathBuf },
    Enable { id: String },
    Disable { id: String },
    Remove { id: String },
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

fn main() -> ExitCode {
    // Parse CLI synchronously first so `emo --version` / `--help` never spawns tokio.
    let cli = Cli::parse();
    let home = EmoHome::resolve(cli.home);

    let result = match cli.command {
        Commands::Setup { dry_run, home_dir } => {
            setup::run_setup(&home, home_dir, dry_run).and_then(|report| print_json(&json!(report)))
        }
        Commands::Plugin {
            action: PluginCmd::Install { path },
        } => install_plugin(&home, &path)
            .map_err(|e| e.to_string())
            .and_then(|info| print_json(&json!({ "installed": info }))),
        other => {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("failed to start async runtime: {e}");
                    return ExitCode::FAILURE;
                }
            };
            rt.block_on(run_async(home, other))
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

async fn run_async(home: EmoHome, cmd: Commands) -> Result<(), String> {
    match cmd {
        Commands::Daemon => {
            let _ = tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_max_level(tracing::Level::INFO)
                .try_init();
            run_daemon(DaemonConfig { home })
                .await
                .map_err(|e| e.to_string())
        }
        Commands::Mcp { actor } => mcp::run_mcp(home, actor).await,
        Commands::Ui { port } => ui::run_ui(home, port).await,
        Commands::Send {
            channel,
            to,
            text,
            stdin,
            reply_to,
            session,
            ttl_ms,
        } => {
            let body = if stdin {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| format!("failed to read stdin: {e}"))?;
                buf.trim_end_matches(['\r', '\n']).to_string()
            } else {
                text.ok_or_else(|| "either --text or --stdin is required".to_string())?
            };
            let client = IpcClient::new(home, Actor::human());
            let data = client
                .call(IpcCommand::PrepareSend {
                    channel,
                    target: to,
                    text: body,
                    reply_to,
                    session_id: session,
                    ttl_ms,
                })
                .await
                .map_err(|e| e.to_string())?;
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
            let data = client.call(command).await.map_err(|e| e.to_string())?;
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
            let data = client.call(command).await.map_err(|e| e.to_string())?;
            print_json(&data)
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
            let data = client.call(command).await.map_err(|e| e.to_string())?;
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
                    let steps: Vec<GoalStepSpec> = serde_json::from_str(&steps_json)
                        .map_err(|e| format!("invalid --steps-json: {e}"))?;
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
                GoalCmd::Cancel { goal_id } => IpcCommand::CancelGoal { goal_id },
            };
            let data = client.call(command).await.map_err(|e| e.to_string())?;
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
            let data = client.call(command).await.map_err(|e| e.to_string())?;
            print_json(&data)
        }
        Commands::Plugin { action } => match action {
            PluginCmd::List => {
                let client = IpcClient::new(home.clone(), Actor::human());
                if let Ok(data) = client.call(IpcCommand::ListPlugins).await {
                    return print_json(&data);
                }
                let installed = list_installed_plugins(&home).map_err(|e| e.to_string())?;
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
                let info = enable_plugin(&home, &id).map_err(|e| e.to_string())?;
                let client = IpcClient::new(home, Actor::human());
                let reloaded = client.call(IpcCommand::ReloadPlugins).await.is_ok();
                print_json(&json!({ "plugin": info, "daemon_reloaded": reloaded }))
            }
            PluginCmd::Disable { id } => {
                let info = disable_plugin(&home, &id).map_err(|e| e.to_string())?;
                let client = IpcClient::new(home, Actor::human());
                let reloaded = client.call(IpcCommand::ReloadPlugins).await.is_ok();
                print_json(&json!({ "plugin": info, "daemon_reloaded": reloaded }))
            }
            PluginCmd::Remove { id } => {
                remove_plugin(&home, &id).map_err(|e| e.to_string())?;
                let client = IpcClient::new(home, Actor::human());
                let reloaded = client.call(IpcCommand::ReloadPlugins).await.is_ok();
                print_json(&json!({ "removed": id, "daemon_reloaded": reloaded }))
            }
            PluginCmd::Install { .. } => unreachable!(),
        },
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
        Commands::Setup { .. } => unreachable!(),
    }
}

fn print_json(value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    println!("{text}");
    Ok(())
}
