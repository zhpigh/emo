//! Stateless stdio MCP server proxying to `emo-daemon` as an `Agent` actor.
//! All visibility, session ownership, and send-approval rules are enforced
//! server-side by `emo-daemon`.

use emo_daemon::{EmoHome, IpcClient};
use emo_proto::{
    Actor, GoalState, IpcCommand, PluginConversationKind, ReceiptStatus, ResponderPolicy,
    ResponderScope, Visibility,
};
use emo_store::{FactStore, SyncResourceType};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::scripting::error_guidance;

const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

pub async fn run_mcp(home: EmoHome, actor_id: String) -> Result<(), String> {
    let client = IpcClient::new(home.clone(), Actor::agent(actor_id));
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("stdin read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                // Never echo raw line (could contain message body).
                let err_resp = jsonrpc_error(Value::Null, -32700, "parse error");
                write_json_line(&mut stdout, &err_resp).await?;
                continue;
            }
        };

        let Some(id) = req.get("id").cloned() else {
            // JSON-RPC notification (e.g. notifications/initialized) -> no response.
            continue;
        };

        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        let response = match method {
            "initialize" => {
                let client_proto = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(MCP_PROTOCOL_VERSION);
                jsonrpc_ok(
                    id,
                    json!({
                        "protocolVersion": client_proto,
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": "emo",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }),
                )
            }
            "ping" => jsonrpc_ok(id, json!({})),
            "tools/list" => jsonrpc_ok(id, json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match dispatch_tool(&home, &client, tool_name, args).await {
                    Ok(data) => jsonrpc_ok(
                        id,
                        json!({
                            "content": [{
                                "type": "text",
                                "text": serde_json::to_string(&data).unwrap_or_else(|_| "{}".into())
                            }],
                            "structuredContent": data,
                            "isError": false
                        }),
                    ),
                    Err((code, msg)) => {
                        let (reason, next_action) = error_guidance(&code, &msg);
                        let err_obj = json!({
                            "error_code": code,
                            "error": msg,
                            "reason": reason,
                            "next_action": next_action
                        });
                        jsonrpc_ok(
                            id,
                            json!({
                                "content": [{
                                    "type": "text",
                                    "text": serde_json::to_string(&err_obj).unwrap_or_default()
                                }],
                                "structuredContent": err_obj,
                                "isError": true
                            }),
                        )
                    }
                }
            }
            _ => jsonrpc_error(id, -32601, &format!("method not found: {method}")),
        };

        write_json_line(&mut stdout, &response).await?;
    }

    Ok(())
}

async fn dispatch_tool(
    home: &EmoHome,
    client: &IpcClient,
    name: &str,
    args: Value,
) -> Result<Value, (String, String)> {
    if name == "get_sync_scope" {
        let resource_raw = opt_str(&args, "resource");
        let db_path = home.facts_db_path();
        if !db_path.exists() {
            return Ok(json!({ "conversations": [], "contacts": [] }));
        }
        let store = FactStore::open_read_only(&db_path).map_err(|e| {
            (
                "store_error".into(),
                format!("failed to open facts.db: {e}"),
            )
        })?;
        return match resource_raw.as_deref() {
            Some("conversations") => {
                let scopes = store
                    .load_sync_scopes(Some(SyncResourceType::Conversations))
                    .map_err(|e| ("store_error".into(), e.to_string()))?;
                Ok(json!({ "resource": "conversations", "scopes": scopes }))
            }
            Some("contacts") => {
                let scopes = store
                    .load_sync_scopes(Some(SyncResourceType::Contacts))
                    .map_err(|e| ("store_error".into(), e.to_string()))?;
                Ok(json!({ "resource": "contacts", "scopes": scopes }))
            }
            None => {
                let conversations = store
                    .load_sync_scopes(Some(SyncResourceType::Conversations))
                    .map_err(|e| ("store_error".into(), e.to_string()))?;
                let contacts = store
                    .load_sync_scopes(Some(SyncResourceType::Contacts))
                    .map_err(|e| ("store_error".into(), e.to_string()))?;
                Ok(json!({ "conversations": conversations, "contacts": contacts }))
            }
            Some(other) => Err((
                "invalid_input".into(),
                format!("invalid resource `{other}`; expected `conversations` or `contacts`"),
            )),
        };
    }

    let cmd = match name {
        "list_channels" => IpcCommand::ListChannels,
        "list_conversations" => IpcCommand::ListConversations {
            channel: opt_str(&args, "channel"),
        },
        "list_contacts" => IpcCommand::ListContacts {
            channel: opt_str(&args, "channel"),
            query: opt_str(&args, "query"),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
        },
        "fetch_messages" => {
            let channel = req_str(&args, "channel")?;
            let conversation_id = req_str(&args, "conversation_id")?;
            IpcCommand::FetchMessages {
                channel,
                conversation_id,
                limit: args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
            }
        }
        "read_messages" => IpcCommand::ReadMessages {
            channel: opt_str(&args, "channel"),
            conversation_id: opt_str(&args, "conversation_id"),
            since_seq: args.get("since_seq").and_then(Value::as_u64),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
        },
        "wait_messages" => IpcCommand::WaitMessages {
            channel: opt_str(&args, "channel"),
            conversation_id: opt_str(&args, "conversation_id"),
            since_seq: args.get("since_seq").and_then(Value::as_u64).unwrap_or(0),
            timeout_ms: args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(10_000),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
        },
        "prepare_send" => {
            let channel = req_str(&args, "channel")?;
            let target = req_str(&args, "target")?;
            let text = req_str(&args, "text")?;
            IpcCommand::PrepareSend {
                channel,
                target,
                text,
                reply_to: opt_str(&args, "reply_to"),
                session_id: opt_str(&args, "session_id"),
                ttl_ms: args.get("ttl_ms").and_then(Value::as_u64),
                contact_id: opt_str(&args, "contact_id"),
                group_id: opt_str(&args, "group_id"),
            }
        }
        "list_sessions" => IpcCommand::ListSessions,
        "list_roster" => IpcCommand::ListRoster {
            channel: opt_str(&args, "channel"),
            group_tag: opt_str(&args, "group_tag"),
            ai_only: args
                .get("ai_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "takeover_conversation" => {
            let channel = req_str(&args, "channel")?;
            let conversation_id = req_str(&args, "conversation_id")?;
            let kind = match opt_str(&args, "kind").as_deref() {
                None => None,
                Some("direct") => Some(PluginConversationKind::Direct),
                Some("group") => Some(PluginConversationKind::Group),
                Some("channel") => Some(PluginConversationKind::Channel),
                Some(other) => {
                    return Err((
                        "invalid_input".into(),
                        format!("invalid conversation kind: {other}"),
                    ));
                }
            };
            let visibility = match opt_str(&args, "visibility").as_deref() {
                None => None,
                Some("source_body") => Some(Visibility::SourceBody),
                Some("handoff_payload") => Some(Visibility::HandoffPayload),
                Some("metadata") => Some(Visibility::Metadata),
                Some(other) => {
                    return Err((
                        "invalid_input".into(),
                        format!("invalid visibility: {other}"),
                    ));
                }
            };
            IpcCommand::TakeoverConversation {
                channel,
                conversation_id,
                title: opt_str(&args, "title"),
                kind,
                owner_name: opt_str(&args, "owner_name"),
                actor_id: opt_str(&args, "actor_id"),
                visibility,
            }
        }
        "handoff_session" => {
            let session_id = req_str(&args, "session_id")?;
            let to_actor = req_str(&args, "to_actor")?;
            let target_visibility = match opt_str(&args, "target_visibility").as_deref() {
                None => None,
                Some("source_body") => Some(Visibility::SourceBody),
                Some("handoff_payload") => Some(Visibility::HandoffPayload),
                Some("metadata") => Some(Visibility::Metadata),
                Some(other) => {
                    return Err((
                        "invalid_input".into(),
                        format!("invalid target_visibility: {other}"),
                    ));
                }
            };
            IpcCommand::HandoffSession {
                session_id,
                to_actor,
                target_visibility,
                expected_revision: args.get("expected_revision").and_then(Value::as_u64),
                note: opt_str(&args, "note"),
            }
        }
        "register_actor" => {
            let capabilities = opt_str_vec(&args, "capabilities")?;
            let channels = opt_str_vec(&args, "channels")?;
            IpcCommand::RegisterActor {
                actor_id: opt_str(&args, "actor_id"),
                display_name: opt_str(&args, "display_name"),
                capabilities,
                channels,
                latency_ms: args
                    .get("latency_ms")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                max_concurrency: args
                    .get("max_concurrency")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                available: args.get("available").and_then(Value::as_bool),
                ttl_ms: args.get("ttl_ms").and_then(Value::as_u64),
            }
        }
        "claim_goal_step" => IpcCommand::ClaimGoalStep {
            goal_id: opt_str(&args, "goal_id"),
            step_id: opt_str(&args, "step_id"),
        },
        "report_step_receipt" => {
            let goal_id = req_str(&args, "goal_id")?;
            let step_id = req_str(&args, "step_id")?;
            let status_raw = req_str(&args, "status")?;
            let status = match status_raw.as_str() {
                "completed" => ReceiptStatus::Completed,
                "failed" => ReceiptStatus::Failed,
                other => {
                    return Err((
                        "invalid_input".into(),
                        format!("invalid receipt status: {other}"),
                    ));
                }
            };
            IpcCommand::ReportStepReceipt {
                goal_id,
                step_id,
                status,
                output: opt_str(&args, "output"),
                outbound_text: opt_str(&args, "outbound_text"),
                action_params: args.get("action_params").cloned(),
                approval_id: opt_str(&args, "approval_id"),
                error_code: opt_str(&args, "error_code"),
            }
        }
        "list_goals" => {
            let state = match opt_str(&args, "state").as_deref() {
                None => None,
                Some("pending") => Some(GoalState::Pending),
                Some("running") => Some(GoalState::Running),
                Some("awaiting_approval") => Some(GoalState::AwaitingApproval),
                Some("completed") => Some(GoalState::Completed),
                Some("circuit_broken") => Some(GoalState::CircuitBroken),
                Some("canceled") => Some(GoalState::Canceled),
                Some(other) => {
                    return Err((
                        "invalid_input".into(),
                        format!("invalid goal state: {other}"),
                    ));
                }
            };
            IpcCommand::ListGoals { state }
        }
        "list_plugin_actions" => IpcCommand::ListPluginActions {
            channel: opt_str(&args, "channel"),
        },
        "invoke_plugin_action" => {
            let channel = req_str(&args, "channel")?;
            let action = req_str(&args, "action")?;
            let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
            IpcCommand::InvokePluginAction {
                channel,
                action,
                params,
                // Agents can never self-approve privileged actions; daemon enforces fail-closed.
                approved: false,
            }
        }
        "get_responder_config" => IpcCommand::ResponderGet {
            channel: opt_str(&args, "channel"),
            conversation_id: opt_str(&args, "conversation_id"),
            contact_id: opt_str(&args, "contact_id"),
            group_id: opt_str(&args, "group_id"),
        },
        "set_responder_config" => {
            let scope_raw = opt_str(&args, "scope").unwrap_or_else(|| "global".to_string());
            let scope = ResponderScope::parse(&scope_raw).ok_or_else(|| {
                (
                    "invalid_input".into(),
                    format!("invalid responder scope: {scope_raw}"),
                )
            })?;
            let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
            if clear {
                if scope == ResponderScope::Global {
                    return Err((
                        "invalid_input".into(),
                        "cannot clear global scope; specify conversation, contact, or group".into(),
                    ));
                }
                let channel = req_str(&args, "channel")?;
                let target_id = req_str(&args, "target_id")?;
                IpcCommand::ResponderClearTarget {
                    scope,
                    channel,
                    target_id,
                }
            } else {
                let harness = req_str(&args, "harness")?;
                let model = opt_str(&args, "model").unwrap_or_default();
                let policy = match opt_str(&args, "policy") {
                    None => ResponderPolicy::RequireApproval,
                    Some(raw) => ResponderPolicy::parse(&raw).ok_or_else(|| {
                        (
                            "invalid_input".into(),
                            format!("invalid responder policy: {raw}"),
                        )
                    })?,
                };
                let max_auto_turns_per_min = args
                    .get("max_auto_turns_per_min")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32);
                if scope == ResponderScope::Global {
                    IpcCommand::ResponderSetGlobal {
                        harness,
                        model,
                        policy,
                        max_auto_turns_per_min,
                    }
                } else {
                    let channel = req_str(&args, "channel")?;
                    let target_id = req_str(&args, "target_id")?;
                    IpcCommand::ResponderSetTarget {
                        scope,
                        channel,
                        target_id,
                        harness,
                        model,
                        policy,
                        max_auto_turns_per_min,
                    }
                }
            }
        }
        "list_responder_rules" => IpcCommand::ResponderList {
            channel: opt_str(&args, "channel"),
        },
        "list_responder_events" => IpcCommand::ResponderEvents {
            channel: opt_str(&args, "channel"),
            conversation_id: opt_str(&args, "conversation_id"),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
        },
        "list_approvals" => IpcCommand::ListApprovals {
            pending_only: args
                .get("pending_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        _ => {
            return Err(("unknown_tool".into(), format!("unknown tool: {name}")));
        }
    };

    client.call(cmd).await.map_err(|err| match err {
        emo_daemon::DaemonError::Ipc { code, message } => (code, message),
        other => ("daemon_error".into(), other.to_string()),
    })
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn req_str(args: &Value, key: &str) -> Result<String, (String, String)> {
    opt_str(args, key).ok_or_else(|| {
        (
            "invalid_input".into(),
            format!("missing required string argument `{key}`"),
        )
    })
}

fn opt_str_vec(args: &Value, key: &str) -> Result<Vec<String>, (String, String)> {
    let Some(val) = args.get(key) else {
        return Ok(Vec::new());
    };
    let Some(arr) = val.as_array() else {
        return Err((
            "invalid_input".into(),
            format!("argument `{key}` must be an array of strings"),
        ));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err((
                "invalid_input".into(),
                format!("argument `{key}` must contain only strings"),
            ));
        };
        out.push(s.to_string());
    }
    Ok(out)
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

async fn write_json_line<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| format!("serialize error: {e}"))?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .map_err(|e| format!("stdout write failed: {e}"))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("stdout flush failed: {e}"))
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_channels",
            "description": "List installed and connected emo channel plugins.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "list_conversations",
            "description": "List live conversations across connected plugins merged with in-memory ring summaries (metadata only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_contacts",
            "description": "List live contacts and groups from connected channel plugins (in-memory only, never persisted to disk).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" },
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "fetch_messages",
            "description": "Fetch recent message history on-demand for a conversation (strictly in-memory, subject to daemon-side actor visibility redaction, never written to disk).",
            "inputSchema": {
                "type": "object",
                "required": ["channel", "conversation_id"],
                "properties": {
                    "channel": { "type": "string" },
                    "conversation_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "read_messages",
            "description": "Read in-memory messages subject to daemon-side actor visibility (unauthorized actors receive text: null).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" },
                    "conversation_id": { "type": "string" },
                    "since_seq": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "wait_messages",
            "description": "Wait server-side for new inbound messages after since_seq without polling.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" },
                    "conversation_id": { "type": "string" },
                    "since_seq": { "type": "integer", "minimum": 0 },
                    "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 60000 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "prepare_send",
            "description": "Stage an outbound message pending explicit single-use human approval (or auto-dispatch directly when the target resolves to AutoReply for this harness and passes the anti-loop circuit breaker).",
            "inputSchema": {
                "type": "object",
                "required": ["channel", "target", "text"],
                "properties": {
                    "channel": { "type": "string" },
                    "target": { "type": "string" },
                    "text": { "type": "string" },
                    "reply_to": { "type": "string" },
                    "session_id": { "type": "string" },
                    "ttl_ms": { "type": "integer", "minimum": 1000, "maximum": 1800000 },
                    "contact_id": { "type": "string" },
                    "group_id": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_sessions",
            "description": "List Stage 2 collaboration sessions visible to this actor.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "list_roster",
            "description": "List managed emo platform roster entries (owner-curated friends/groups plus any conversations auto-surfaced by active AI takeover) with source-channel badges.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" },
                    "group_tag": { "type": "string" },
                    "ai_only": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "takeover_conversation",
            "description": "Take over a conversation (curated or uncurated) as this AI actor. Automatically surfaces uncurated conversations into the managed emo roster with their source-channel badge so the human owner always sees active AI control.",
            "inputSchema": {
                "type": "object",
                "required": ["channel", "conversation_id"],
                "properties": {
                    "channel": { "type": "string" },
                    "conversation_id": { "type": "string" },
                    "title": { "type": "string" },
                    "kind": { "type": "string", "enum": ["direct", "group", "channel"] },
                    "owner_name": { "type": "string" },
                    "actor_id": { "type": "string" },
                    "visibility": { "type": "string", "enum": ["source_body", "handoff_payload", "metadata"] }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "handoff_session",
            "description": "Atomically hand off an assigned collaboration session to another actor.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "to_actor"],
                "properties": {
                    "session_id": { "type": "string" },
                    "to_actor": { "type": "string" },
                    "target_visibility": {
                        "type": "string",
                        "enum": ["source_body", "handoff_payload", "metadata"]
                    },
                    "expected_revision": { "type": "integer", "minimum": 1 },
                    "note": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "register_actor",
            "description": "Register or refresh heartbeat for this AI actor with capability tags, channel affinities, and latency hint.",
            "inputSchema": {
                "type": "object",
                "required": ["capabilities"],
                "properties": {
                    "actor_id": { "type": "string" },
                    "display_name": { "type": "string" },
                    "capabilities": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "channels": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "latency_ms": { "type": "integer", "minimum": 0 },
                    "max_concurrency": { "type": "integer", "minimum": 1 },
                    "available": { "type": "boolean" },
                    "ttl_ms": { "type": "integer", "minimum": 1000, "maximum": 3600000 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "claim_goal_step",
            "description": "Claim a dispatched Stage 3 goal step assigned to this actor (returns ephemeral in-memory step input and upstream outputs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal_id": { "type": "string" },
                    "step_id": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "report_step_receipt",
            "description": "Report completion or failure receipt for an assigned goal step. Outbound delivery steps automatically stage a pending human approval.",
            "inputSchema": {
                "type": "object",
                "required": ["goal_id", "step_id", "status"],
                "properties": {
                    "goal_id": { "type": "string" },
                    "step_id": { "type": "string" },
                    "status": {
                        "type": "string",
                        "enum": ["completed", "failed"]
                    },
                    "output": { "type": "string" },
                    "outbound_text": { "type": "string" },
                    "action_params": { "type": "object" },
                    "approval_id": { "type": "string" },
                    "error_code": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_goals",
            "description": "List Stage 3 autonomous goals (metadata, step routing, receipts, and circuit-breaker status).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "state": {
                        "type": "string",
                        "enum": ["pending", "running", "awaiting_approval", "completed", "circuit_broken", "canceled"]
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_plugin_actions",
            "description": "List platform-unique extension actions declared by installed channel plugins.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "invoke_plugin_action",
            "description": "Invoke a plugin-declared extension action. Actions declaring requires_approval=true fail closed for non-human actors.",
            "inputSchema": {
                "type": "object",
                "required": ["channel", "action"],
                "properties": {
                    "channel": { "type": "string" },
                    "action": { "type": "string" },
                    "params": { "type": "object" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "get_responder_config",
            "description": "Resolve the effective cascading AI responder (Conversation > Group/Contact > Global) and policy for a target.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" },
                    "conversation_id": { "type": "string" },
                    "contact_id": { "type": "string" },
                    "group_id": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "set_responder_config",
            "description": "Set or clear a global or per-target (conversation/contact/group) cascading AI responder rule (harness, model, policy, max_auto_turns_per_min).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": { "type": "string", "enum": ["global", "contact", "group", "conversation"] },
                    "channel": { "type": "string" },
                    "target_id": { "type": "string" },
                    "harness": { "type": "string" },
                    "model": { "type": "string" },
                    "policy": { "type": "string", "enum": ["require_approval", "auto_reply", "manual_only"] },
                    "max_auto_turns_per_min": { "type": "integer", "minimum": 0, "maximum": 60 },
                    "clear": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_responder_rules",
            "description": "List all configured cascading AI responder rules (global default and per-target overrides).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_responder_events",
            "description": "List recent metadata-only inbound cascading responder routing events and active anti-loop circuit breakers (zero message bodies).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": { "type": "string" },
                    "conversation_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_approvals",
            "description": "List metadata-only send approval statuses (pending, sent, rejected, expired) so AI agents can verify human approval receipts without accessing other actors' bodies.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pending_only": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "get_sync_scope",
            "description": "Inspect the human owner's opt-in loading scope (selected vs all) for conversations and contacts per channel (metadata only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "resource": { "type": "string", "enum": ["conversations", "contacts"] }
                },
                "additionalProperties": false
            }
        }
    ])
}
