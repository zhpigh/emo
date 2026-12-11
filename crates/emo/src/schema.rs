//! Machine-readable JSON schema (`emo schema`) describing every `IpcCommand`,
//! `emo batch` syntax & interpolation, `emo rpc` framing, hard boundaries,
//! exit codes, and zero-dependency Python & Shell script examples.

use emo_proto::PROTOCOL_VERSION;
use serde_json::{Value, json};

pub fn build_schema() -> Value {
    json!({
        "schema_version": "1",
        "emo_version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "boundaries": {
            "single_daemon": "One resident `emo daemon` owns all channel plugins on a private 0600 Unix-domain socket inside a 0700 run directory.",
            "local_ipc_only": "All clients (`emo`, `emo mcp`, `emo batch`, `emo rpc`, `emo ui`) communicate strictly over local Unix-domain socket IPC; never direct channel APIs or public listeners.",
            "zero_disk_body": "Message bodies, goal descriptions, step inputs/outputs, and handoff notes stay in RAM only (Zeroizing) and are NEVER written to facts.db, logs, or temp files.",
            "human_approval_required": "AI actors may stage outbound sends via `prepare_send` or `report_step_receipt`, but only the human owner (`emo approve <id>` or `emo ui`) may approve and send.",
            "server_side_actor_enforcement": "Every IPC request carries an actor enforced daemon-side. `emo rpc` and `emo batch --actor <id>` always run as `ActorKind::Agent` and cannot impersonate `human`, bypass visibility redaction, or self-approve sends.",
            "auto_surface_on_ai_takeover": "Whenever ANY AI takes over or is assigned to an uncurated conversation (`takeover_conversation`, `create_session`, `assign_session`, `handoff_session`, or `dispatch_goal`), `emo-daemon` immediately surfaces it in the managed roster (`source = ai_takeover`) with its source-channel badge — zero shadow AI takeovers."
        },
        "exit_codes": {
            "0": "success",
            "1": "runtime, daemon, or batch step failure",
            "2": "invalid CLI arguments, malformed JSON/NDJSON, or interpolation error",
            "3": "forbidden or unauthorized",
            "4": "daemon not running",
            "5": "state conflict (approval replayed/expired/rejected/mismatch, revision conflict, invalid transition, circuit broken, no eligible actor)"
        },
        "cli": {
            "status": "emo status --json",
            "channels": "emo channels --json",
            "conversations": "emo conversations [--channel <c>] [--limit <n>] --json",
            "contacts": "emo contacts [--channel <c>] [--query <q>] [--limit <n>] --json",
            "fetch": "emo fetch --channel <c> --conversation <conv> [--limit <n>] --json",
            "approvals": "emo approvals [--pending-only] --json",
            "scope_get": "emo scope get [--resource conversations|contacts] --json",
            "scope_set": "emo scope set --resource conversations|contacts --channel <c> --mode selected|all [--id <id>...]",
            "send_safe_stdin": "printf '%s' 'Draft reply' | emo send --channel loopback --to conv_1 --text-stdin",
            "skill": "emo skill",
            "schema": "emo schema",
            "setup": "emo setup [--dry-run] [--home-dir <path>] [--json]",
            "pair": "emo pair [--listen] [--bind 127.0.0.1:0] [--stop] [--endpoint <url>] [--relay <url>] [--name <label>] [--ttl-secs <u64>] [--json]",
            "responder_get": "emo responder get [--channel <c> --conversation <conv> --contact <id> --group <id>]",
            "responder_set_global": "emo responder set-global --harness <h> --model <m> [--policy require-approval|auto-reply|manual-only] [--max-turns <n>]",
            "responder_set_target": "emo responder set-target --scope conversation|contact|group --channel <c> --target <id> --harness <h> --model <m> [--policy ...]",
            "responder_clear_target": "emo responder clear-target --scope conversation|contact|group --channel <c> --target <id>",
            "responder_list": "emo responder list [--channel <c>]",
            "responder_events": "emo responder events [--channel <c>] [--conversation <conv>] [--limit <n>]",
            "goal_run": "emo goal run <goal_id>",
            "rsi_bench": "emo rsi bench [--budget-binary-mib <f64>] [--budget-startup-ms <f64>] [--budget-rss-mib <f64>] [--budget-batch-ms <f64>]"
        },
        "batch": {
            "command": "emo batch [--file <path>] [--actor <id>] [--continue-on-error]",
            "description": "Execute N sequential IpcCommands over ONE persistent Unix-socket connection in a single process invocation.",
            "input_formats": [
                "JSON array: [{\"cmd\": \"list_channels\"}, ...]",
                "NDJSON: one JSON IpcCommand object per line"
            ],
            "interpolation": {
                "syntax": [
                    "$steps.<index>.<dot.path>",
                    "$prev.<dot.path>",
                    "${steps.<index>.<dot.path>}",
                    "${prev.<dot.path>}"
                ],
                "typed_whole_value": "When a JSON string is solely a reference (e.g. \"$prev.session.revision\"), it resolves to the native JSON type (integer, string, boolean, array, object).",
                "string_embedded": "When embedded in surrounding text (e.g. \"Re: $steps.0.channels.0.channel_id\"), resolved values are stringified; unrelated `$` strings like `$50` are left untouched.",
                "array_indexing": "Supports both dot numeric segments (`channels.0.channel_id`) and bracket notation (`channels[0].channel_id`)."
            },
            "security": {
                "actor_flag": "Passing `--actor <id>` enforces `ActorKind::Agent` on the daemon side and rejects reserved id `human`.",
                "no_auto_approve": "`approve_send` is unconditionally forbidden inside `emo batch`; explicit human confirmation via `emo approve` or `emo ui` is mandatory."
            },
            "example": [
                { "cmd": "list_channels" },
                { "cmd": "read_messages", "channel": "$steps.0.channels.0.channel_id", "limit": 10 },
                {
                    "cmd": "create_session",
                    "channel": "$steps.0.channels.0.channel_id",
                    "conversation_id": "$steps.1.messages.0.envelope.conversation_id",
                    "assigned_actor": "ai-a",
                    "assigned_visibility": "source_body"
                },
                {
                    "cmd": "handoff_session",
                    "session_id": "$prev.session.session_id",
                    "to_actor": "ai-b",
                    "target_visibility": "source_body",
                    "expected_revision": "$prev.session.revision"
                },
                {
                    "cmd": "prepare_send",
                    "channel": "$steps.0.channels.0.channel_id",
                    "target": "$steps.1.messages.0.envelope.conversation_id",
                    "session_id": "$steps.2.session.session_id",
                    "text": "Draft reply for $steps.1.messages.0.envelope.conversation_id"
                }
            ]
        },
        "rpc": {
            "command": "emo rpc [--actor <id>]",
            "description": "Streaming NDJSON stdio <-> daemon Unix socket bridge with automatic capability auth and persistent connection reuse.",
            "framing": "Write one JSON IpcCommand per line to stdin (optional `request_id` field for correlation); read one JSON IpcResponse per line from stdout.",
            "persistent_connection": true,
            "auto_auth": true,
            "actor_enforcement": "Always binds `ActorKind::Agent` (defaults to `rpc-agent`); reserved id `human` is forbidden; daemon enforces visibility redaction and forbids self-approval.",
            "request_example": {
                "request_id": "req-1",
                "cmd": "read_messages",
                "channel": "loopback",
                "limit": 20
            },
            "response_envelope": {
                "protocol_version": PROTOCOL_VERSION,
                "request_id": "req-1",
                "ok": true,
                "data": {},
                "error_code": "string (present when ok=false)",
                "error_message": "string (present when ok=false)"
            }
        },
        "ipc_commands": ipc_command_schemas(),
        "examples": {
            "python_rpc": PYTHON_RPC_EXAMPLE,
            "shell_batch": SHELL_BATCH_EXAMPLE,
            "shell_send_stdin": SHELL_SEND_STDIN_EXAMPLE
        }
    })
}

fn ipc_command_schemas() -> Value {
    let mut cmds = Vec::new();
    if let Value::Array(arr) = ipc_core_command_schemas() {
        cmds.extend(arr);
    }
    if let Value::Array(arr) = ipc_management_and_stage3_schemas() {
        cmds.extend(arr);
    }
    Value::Array(cmds)
}

fn ipc_core_command_schemas() -> Value {
    json!([
        {
            "cmd": "ping",
            "actor_requirement": "any",
            "description": "Check daemon liveness, version, and PID.",
            "fields": {}
        },
        {
            "cmd": "daemon_status",
            "actor_requirement": "any",
            "description": "Return daemon running state, PID, uptime, RSS, and connected channels.",
            "fields": {}
        },
        {
            "cmd": "shutdown",
            "actor_requirement": "human_only",
            "description": "Gracefully shut down the resident emo-daemon.",
            "fields": {}
        },
        {
            "cmd": "doctor",
            "actor_requirement": "any",
            "description": "Return daemon health, ring counts, metadata row counts, registered actors, and channel statuses.",
            "fields": {}
        },
        {
            "cmd": "pair_create",
            "aliases": ["pair.create"],
            "actor_requirement": "human_only",
            "description": "Generate an ephemeral in-memory X25519 desktop pairing keypair, short-lived one-time pairing code (default 5 min TTL), emo-pair://v1 URI, and terminal QR code for iOS/Android/HarmonyOS pairing.",
            "fields": {
                "endpoint": "optional string (wss://, https://, ws://, http://, or tcp://)",
                "relay": "optional string (wss:// or https://)",
                "device_name": "optional string (<= 128 chars)",
                "ttl_ms": "optional u64 (30000..=900000, default 300000)"
            }
        },
        {
            "cmd": "pair_start_listener",
            "aliases": ["pair.start_listener", "pair.listen"],
            "actor_requirement": "human_only",
            "description": "Opt-in start of the daemon's live X25519 + HKDF-SHA256 + ChaCha20-Poly1305 mobile transport TCP listener (disabled by default: zero open ports).",
            "fields": {
                "bind": "optional socket address string (default 127.0.0.1:0)"
            }
        },
        {
            "cmd": "pair_stop_listener",
            "aliases": ["pair.stop_listener"],
            "actor_requirement": "human_only",
            "description": "Stop the opt-in mobile E2EE TCP listener, closing the port and zeroizing all active mobile sessions.",
            "fields": {}
        },
        {
            "cmd": "list_channels",
            "actor_requirement": "any",
            "description": "List connected channel plugins and their capabilities.",
            "fields": {}
        },
        {
            "cmd": "list_conversations",
            "actor_requirement": "any",
            "description": "List live conversations merging plugin chat lists with in-memory ring summaries (metadata only).",
            "fields": {
                "channel": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "list_plugin_conversations",
            "actor_requirement": "any",
            "description": "Pull live conversation lists directly from connected plugins declaring `list_conversations` (metadata only).",
            "fields": {
                "channel": { "type": "string", "optional": true },
                "limit": { "type": "integer", "optional": true }
            }
        },
        {
            "cmd": "list_contacts",
            "actor_requirement": "any",
            "description": "Pull live contacts/groups directory from connected plugins declaring `list_contacts` (in-memory only, never persisted).",
            "fields": {
                "channel": { "type": "string", "optional": true },
                "query": { "type": "string", "optional": true },
                "limit": { "type": "integer", "optional": true }
            }
        },
        {
            "cmd": "fetch_messages",
            "actor_requirement": "any (visibility-filtered server-side; unauthorized agents receive text: null)",
            "description": "Pull recent message history on-demand for a conversation (falls back to in-memory ring; never persisted to disk).",
            "fields": {
                "channel": { "type": "string", "required": true },
                "conversation_id": { "type": "string", "required": true },
                "limit": { "type": "integer", "optional": true }
            }
        },
        {
            "cmd": "read_messages",
            "actor_requirement": "any (visibility-filtered server-side; unauthorized agents receive text: null)",
            "description": "Read in-memory messages subject to daemon-side actor visibility.",
            "fields": {
                "channel": { "type": "string", "optional": true },
                "conversation_id": { "type": "string", "optional": true },
                "since_seq": { "type": "integer", "optional": true },
                "limit": { "type": "integer", "optional": true }
            }
        },
        {
            "cmd": "wait_messages",
            "actor_requirement": "any (visibility-filtered server-side)",
            "description": "Wait server-side for new inbound messages after `since_seq` without polling.",
            "fields": {
                "channel": { "type": "string", "optional": true },
                "conversation_id": { "type": "string", "optional": true },
                "since_seq": { "type": "integer", "required": true },
                "timeout_ms": { "type": "integer", "required": true },
                "limit": { "type": "integer", "optional": true }
            }
        },
        {
            "cmd": "prepare_send",
            "aliases": ["send", "auto_reply"],
            "actor_requirement": "assigned_agent_or_human_or_configured_responder",
            "description": "Stage an outbound message pending explicit single-use human approval (or auto-dispatch directly when the target resolves to AutoReply for the matching AI harness and passes the anti-loop circuit breaker; fails closed on ManualOnly).",
            "fields": {
                "channel": { "type": "string", "required": true },
                "target": { "type": "string", "required": true },
                "text": { "type": "string", "required": true },
                "reply_to": { "type": "string", "optional": true },
                "session_id": { "type": "string", "optional": true },
                "ttl_ms": { "type": "integer", "optional": true },
                "contact_id": { "type": "string", "optional": true },
                "group_id": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "list_approvals",
            "actor_requirement": "any (body previews visible to human only)",
            "description": "List pending or historical outbound send approvals.",
            "fields": {
                "pending_only": { "type": "boolean", "optional": true, "default": false }
            }
        },
        {
            "cmd": "approve_send",
            "actor_requirement": "human_only (forbidden for agents and emo batch)",
            "description": "Approve and transmit a pending outbound send once.",
            "fields": {
                "approval_id": { "type": "string", "required": true },
                "expected_body_sha256": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "reject_send",
            "actor_requirement": "human_only",
            "description": "Reject and zeroize a pending outbound send.",
            "fields": {
                "approval_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "create_session",
            "actor_requirement": "human_only",
            "description": "Create a Stage 2 collaboration session for a channel conversation.",
            "fields": {
                "channel": { "type": "string", "required": true },
                "conversation_id": { "type": "string", "required": true },
                "assigned_actor": { "type": "string", "optional": true },
                "assigned_visibility": { "type": "string", "enum": ["source_body", "handoff_payload", "metadata"], "optional": true }
            }
        },
        {
            "cmd": "list_sessions",
            "actor_requirement": "any (filtered to visible sessions for agents)",
            "description": "List Stage 2 collaboration sessions.",
            "fields": {}
        },
        {
            "cmd": "assign_session",
            "actor_requirement": "human_only",
            "description": "Assign a collaboration session to an actor with an explicit visibility tier.",
            "fields": {
                "session_id": { "type": "string", "required": true },
                "actor_id": { "type": "string", "required": true },
                "visibility": { "type": "string", "enum": ["source_body", "handoff_payload", "metadata"], "required": true }
            }
        },
        {
            "cmd": "handoff_session",
            "actor_requirement": "assigned_agent_or_human",
            "description": "Atomically hand off a session to another actor, bumping revision and demoting the previous agent.",
            "fields": {
                "session_id": { "type": "string", "required": true },
                "to_actor": { "type": "string", "required": true },
                "target_visibility": { "type": "string", "enum": ["source_body", "handoff_payload", "metadata"], "optional": true },
                "expected_revision": { "type": "integer", "optional": true },
                "note": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "resolve_session",
            "actor_requirement": "assigned_agent_or_human",
            "description": "Resolve a collaboration session and wipe transient in-memory handoff notes.",
            "fields": {
                "session_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "list_roster",
            "actor_requirement": "any",
            "description": "List managed emo platform roster entries (owner-curated + auto-surfaced AI takeovers) with source-channel badges.",
            "fields": {
                "channel": { "type": "string", "optional": true },
                "group_tag": { "type": "string", "optional": true },
                "ai_only": { "type": "boolean", "optional": true, "default": false }
            }
        },
        {
            "cmd": "pin_roster_entry",
            "actor_requirement": "human_only",
            "description": "Curate (pin) a friend, group, or friend-group into the managed emo roster with its source-channel badge.",
            "fields": {
                "channel": { "type": "string", "required": true },
                "conversation_id": { "type": "string", "required": true },
                "title": { "type": "string", "optional": true },
                "kind": { "type": "string", "enum": ["direct", "group", "channel"], "optional": true },
                "owner_name": { "type": "string", "optional": true },
                "group_tag": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "unpin_roster_entry",
            "actor_requirement": "human_only",
            "description": "Remove a curated entry from the roster (remains surfaced if an AI takeover session is currently active).",
            "fields": {
                "channel": { "type": "string", "required": true },
                "conversation_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "takeover_conversation",
            "actor_requirement": "any (agents take over for themselves; human specifies actor_id)",
            "description": "Take over a conversation (curated or uncurated) as an AI actor; immediately auto-surfaces uncurated chats into the managed roster with their source-channel badge.",
            "fields": {
                "channel": { "type": "string", "required": true },
                "conversation_id": { "type": "string", "required": true },
                "title": { "type": "string", "optional": true },
                "kind": { "type": "string", "enum": ["direct", "group", "channel"], "optional": true },
                "owner_name": { "type": "string", "optional": true },
                "actor_id": { "type": "string", "optional": true },
                "visibility": { "type": "string", "enum": ["source_body", "handoff_payload", "metadata"], "optional": true }
            }
        },
        {
            "cmd": "list_plugins",
            "actor_requirement": "any",
            "description": "List installed and running out-of-process channel plugins.",
            "fields": {}
        }
    ])
}

fn ipc_management_and_stage3_schemas() -> Value {
    json!([
        {
            "cmd": "reload_plugins",
            "actor_requirement": "human_only",
            "description": "Reload enabled channel plugins from $EMO_HOME/plugins.",
            "fields": {}
        },
        {
            "cmd": "enable_plugin",
            "actor_requirement": "human_only",
            "description": "Enable an installed plugin and hot-reload it in the daemon.",
            "fields": {
                "plugin_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "disable_plugin",
            "actor_requirement": "human_only",
            "description": "Disable an installed plugin and stop its subprocess.",
            "fields": {
                "plugin_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "set_plugin_secrets",
            "actor_requirement": "human_only",
            "description": "Write-only per-plugin secret store update ($EMO_HOME/secrets/<plugin_id>.json, 0600); never returns secret values.",
            "fields": {
                "plugin_id": { "type": "string", "required": true },
                "secrets": { "type": "object<string,string>", "required": true },
                "merge": { "type": "boolean", "optional": true, "default": false },
                "enable": { "type": "boolean", "optional": true, "default": false }
            }
        },
        {
            "cmd": "clear_plugin_secrets",
            "actor_requirement": "human_only",
            "description": "Remove per-plugin secret file and reload the plugin.",
            "fields": {
                "plugin_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "auth_start_plugin",
            "actor_requirement": "human_only",
            "description": "Start generic plugin interactive auth (QR / fields / OAuth) via HostToPlugin::AuthStart.",
            "fields": {
                "plugin_id": { "type": "string", "required": true },
                "params": { "type": "object", "optional": true },
                "enable": { "type": "boolean", "optional": true, "default": true }
            }
        },
        {
            "cmd": "auth_poll_plugin",
            "actor_requirement": "human_only",
            "description": "Poll or submit fields for an active generic plugin auth session via HostToPlugin::AuthPoll.",
            "fields": {
                "auth_session_id": { "type": "string", "required": true },
                "params": { "type": "object", "optional": true },
                "enable": { "type": "boolean", "optional": true }
            }
        },
        {
            "cmd": "auth_cancel_plugin",
            "actor_requirement": "human_only",
            "description": "Cancel an active plugin auth session and stop its subprocess.",
            "fields": {
                "auth_session_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "list_plugin_actions",
            "actor_requirement": "any",
            "description": "List platform-unique extension actions declared by channel plugins.",
            "fields": {
                "channel": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "invoke_plugin_action",
            "actor_requirement": "any (actions with requires_approval=true require human owner + approved=true)",
            "description": "Invoke a plugin-declared extension action (in-memory only, never persisted).",
            "fields": {
                "channel": { "type": "string", "required": true },
                "action": { "type": "string", "required": true },
                "params": { "type": "object", "optional": true },
                "approved": { "type": "boolean", "optional": true, "default": false }
            }
        },
        {
            "cmd": "register_actor",
            "actor_requirement": "any",
            "description": "Register or refresh heartbeat for an AI actor with capability tags, channel affinities, and latency hint.",
            "fields": {
                "actor_id": { "type": "string", "optional": true },
                "display_name": { "type": "string", "optional": true },
                "capabilities": { "type": "array<string>", "optional": true },
                "channels": { "type": "array<string>", "optional": true },
                "latency_ms": { "type": "integer", "optional": true },
                "max_concurrency": { "type": "integer", "optional": true },
                "available": { "type": "boolean", "optional": true },
                "ttl_ms": { "type": "integer", "optional": true }
            }
        },
        {
            "cmd": "list_actors",
            "actor_requirement": "any",
            "description": "List live registered AI actors and their health/concurrency state.",
            "fields": {}
        },
        {
            "cmd": "create_goal",
            "actor_requirement": "human_only",
            "description": "Create a Stage 3 autonomous goal with a step DAG and execution budget.",
            "fields": {
                "description": { "type": "string", "required": true },
                "channel": { "type": "string", "optional": true },
                "target": { "type": "string", "optional": true },
                "steps": { "type": "array<GoalStepSpec>", "required": true },
                "budget": { "type": "GoalBudget", "optional": true },
                "auto_dispatch": { "type": "boolean", "optional": true, "default": false }
            }
        },
        {
            "cmd": "list_goals",
            "actor_requirement": "any",
            "description": "List Stage 3 goals (metadata, routing, receipts, circuit-breaker status).",
            "fields": {
                "state": { "type": "string", "enum": ["pending", "running", "awaiting_approval", "completed", "circuit_broken", "canceled"], "optional": true }
            }
        },
        {
            "cmd": "get_goal",
            "actor_requirement": "any (description visible to human only while active)",
            "description": "Inspect a single Stage 3 goal.",
            "fields": {
                "goal_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "dispatch_goal",
            "actor_requirement": "human_only",
            "description": "Dispatch ready steps of a Stage 3 goal through the autonomous router.",
            "fields": {
                "goal_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "run_goal",
            "aliases": ["goal.run", "goal.advance", "advance_goal"],
            "actor_requirement": "human_only",
            "description": "Validate DAG acyclicity and autonomously advance ready steps across online Harness actors in topological order, halting at explicit human approval gates for outbound delivery or privileged plugin actions.",
            "fields": {
                "goal_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "cancel_goal",
            "actor_requirement": "human_only",
            "description": "Cancel a Stage 3 goal and zeroize its in-memory payloads.",
            "fields": {
                "goal_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "claim_goal_step",
            "actor_requirement": "assigned_agent",
            "description": "Claim an assigned Stage 3 step and read its ephemeral in-memory input and upstream outputs.",
            "fields": {
                "goal_id": { "type": "string", "optional": true },
                "step_id": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "report_step_receipt",
            "actor_requirement": "assigned_agent",
            "description": "Report completion or failure receipt for a claimed step; outbound steps stage a pending human approval.",
            "fields": {
                "goal_id": { "type": "string", "required": true },
                "step_id": { "type": "string", "required": true },
                "status": { "type": "string", "enum": ["completed", "failed"], "required": true },
                "output": { "type": "string", "optional": true },
                "outbound_text": { "type": "string", "optional": true },
                "action_params": { "type": "object", "optional": true },
                "approval_id": { "type": "string", "optional": true },
                "error_code": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "responder_get",
            "actor_requirement": "any",
            "description": "Resolve effective cascading AI responder (Conversation > Group/Contact > Global) and policy for a target.",
            "fields": {
                "channel": { "type": "string", "optional": true },
                "conversation_id": { "type": "string", "optional": true },
                "contact_id": { "type": "string", "optional": true },
                "group_id": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "responder_set_global",
            "actor_requirement": "any",
            "description": "Set the global default AI responder harness, model, reply policy, and max_auto_turns_per_min.",
            "fields": {
                "harness": { "type": "string", "required": true },
                "model": { "type": "string", "required": true },
                "policy": { "type": "string", "enum": ["require_approval", "auto_reply", "manual_only"], "optional": true, "default": "require_approval" },
                "max_auto_turns_per_min": { "type": "integer", "optional": true, "default": 6 }
            }
        },
        {
            "cmd": "responder_set_target",
            "actor_requirement": "any",
            "description": "Set a per-conversation, per-contact, or per-group AI responder override.",
            "fields": {
                "scope": { "type": "string", "enum": ["contact", "group", "conversation"], "required": true },
                "channel": { "type": "string", "required": true },
                "target_id": { "type": "string", "required": true },
                "harness": { "type": "string", "required": true },
                "model": { "type": "string", "required": true },
                "policy": { "type": "string", "enum": ["require_approval", "auto_reply", "manual_only"], "optional": true, "default": "require_approval" },
                "max_auto_turns_per_min": { "type": "integer", "optional": true, "default": 6 }
            }
        },
        {
            "cmd": "responder_clear_target",
            "actor_requirement": "any",
            "description": "Remove a per-target AI responder override so it inherits the global rule.",
            "fields": {
                "scope": { "type": "string", "enum": ["contact", "group", "conversation"], "required": true },
                "channel": { "type": "string", "required": true },
                "target_id": { "type": "string", "required": true }
            }
        },
        {
            "cmd": "responder_list",
            "actor_requirement": "any",
            "description": "List all configured global and per-target AI responder rules.",
            "fields": {
                "channel": { "type": "string", "optional": true }
            }
        },
        {
            "cmd": "responder_events",
            "aliases": ["responder.events"],
            "actor_requirement": "any",
            "description": "List recent metadata-only inbound cascading responder routing events and active anti-loop circuit breakers (zero message bodies).",
            "fields": {
                "channel": { "type": "string", "optional": true },
                "conversation_id": { "type": "string", "optional": true },
                "limit": { "type": "integer", "optional": true }
            }
        }
    ])
}

const PYTHON_RPC_EXAMPLE: &str = r#"import json, subprocess

proc = subprocess.Popen(
    ["emo", "rpc", "--actor", "ai-script"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    text=True,
    bufsize=1,
)

def rpc(cmd):
    proc.stdin.write(json.dumps(cmd) + "\n")
    proc.stdin.flush()
    return json.loads(proc.stdout.readline())

channels = rpc({"cmd": "list_channels"})
msgs = rpc({"cmd": "read_messages", "channel": "loopback", "limit": 20})
for m in msgs.get("data", {}).get("messages", []):
    if m.get("text"):
        staged = rpc({
            "cmd": "prepare_send",
            "channel": m["envelope"]["source"],
            "target": m["envelope"]["conversation_id"],
            "text": "Draft reply staged for human approval",
        })
        print(json.dumps(staged))

proc.stdin.close()
proc.wait()"#;

const SHELL_BATCH_EXAMPLE: &str = r#"emo batch --actor ai-script <<'EOF'
[
  {"cmd": "list_channels"},
  {"cmd": "read_messages", "channel": "$steps.0.channels.0.channel_id", "limit": 10},
  {"cmd": "list_sessions"},
  {
    "cmd": "prepare_send",
    "channel": "$steps.0.channels.0.channel_id",
    "target": "$steps.2.sessions.0.conversation_id",
    "session_id": "$steps.2.sessions.0.session_id",
    "text": "Draft reply staged for human approval"
  }
]
EOF"#;

const SHELL_SEND_STDIN_EXAMPLE: &str = r#"printf '%s' 'Draft outbound message' | emo send --channel loopback --to conv_1 --text-stdin"#;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn schema_covers_every_ipc_command_variant() {
        let schema = build_schema();
        let listed: BTreeSet<&str> = schema["ipc_commands"]
            .as_array()
            .expect("ipc_commands array")
            .iter()
            .map(|entry| entry["cmd"].as_str().expect("cmd string"))
            .collect();

        let expected: BTreeSet<&str> = [
            "ping",
            "daemon_status",
            "shutdown",
            "doctor",
            "pair_create",
            "pair_start_listener",
            "pair_stop_listener",
            "list_channels",
            "list_conversations",
            "list_plugin_conversations",
            "list_contacts",
            "fetch_messages",
            "read_messages",
            "wait_messages",
            "prepare_send",
            "list_approvals",
            "approve_send",
            "reject_send",
            "create_session",
            "list_sessions",
            "assign_session",
            "handoff_session",
            "resolve_session",
            "list_roster",
            "pin_roster_entry",
            "unpin_roster_entry",
            "takeover_conversation",
            "list_plugins",
            "reload_plugins",
            "enable_plugin",
            "disable_plugin",
            "set_plugin_secrets",
            "clear_plugin_secrets",
            "auth_start_plugin",
            "auth_poll_plugin",
            "auth_cancel_plugin",
            "list_plugin_actions",
            "invoke_plugin_action",
            "register_actor",
            "list_actors",
            "create_goal",
            "list_goals",
            "get_goal",
            "dispatch_goal",
            "run_goal",
            "cancel_goal",
            "claim_goal_step",
            "report_step_receipt",
            "responder_get",
            "responder_set_global",
            "responder_set_target",
            "responder_clear_target",
            "responder_list",
            "responder_events",
        ]
        .into_iter()
        .collect();

        assert_eq!(listed, expected);
        assert!(
            schema["examples"]["python_rpc"]
                .as_str()
                .unwrap()
                .contains("emo")
        );
        assert!(
            schema["examples"]["shell_batch"]
                .as_str()
                .unwrap()
                .contains("emo batch")
        );
    }
}
