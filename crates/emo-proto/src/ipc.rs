use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Actor, GoalBudget, GoalState, GoalStepSpec, PROTOCOL_VERSION, PluginConversationKind,
    ReceiptStatus, ResponderPolicy, ResponderScope, Visibility,
};

/// Authenticated IPC request sent by stateless clients (`emo`, `emo mcp`, `emo ui`)
/// to the resident `emo-daemon` over the private Unix-domain socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcRequest {
    pub protocol_version: u32,
    pub request_id: String,
    pub token: String,
    pub actor: Actor,
    pub command: IpcCommand,
}

impl IpcRequest {
    pub fn new(
        request_id: impl Into<String>,
        token: impl Into<String>,
        actor: Actor,
        command: IpcCommand,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            token: token.into(),
            actor,
            command,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcCommand {
    Ping,
    DaemonStatus,
    Shutdown,
    Doctor,
    #[serde(alias = "pair.create")]
    PairCreate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
    },
    #[serde(alias = "pair.start_listener", alias = "pair.listen")]
    PairStartListener {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bind: Option<String>,
    },
    #[serde(alias = "pair.stop_listener")]
    PairStopListener,
    ListChannels,
    ListConversations {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
    },
    ListPluginConversations {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    ListContacts {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    FetchMessages {
        channel: String,
        conversation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    ReadMessages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    WaitMessages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_id: Option<String>,
        since_seq: u64,
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    #[serde(alias = "send", alias = "auto_reply")]
    PrepareSend {
        channel: String,
        target: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        contact_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
    },
    ListApprovals {
        #[serde(default)]
        pending_only: bool,
    },
    ApproveSend {
        approval_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_body_sha256: Option<String>,
    },
    RejectSend {
        approval_id: String,
    },
    CreateSession {
        channel: String,
        conversation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assigned_actor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assigned_visibility: Option<Visibility>,
    },
    ListSessions,
    AssignSession {
        session_id: String,
        actor_id: String,
        visibility: Visibility,
    },
    HandoffSession {
        session_id: String,
        to_actor: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_visibility: Option<Visibility>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    ResolveSession {
        session_id: String,
    },
    ListRoster {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_tag: Option<String>,
        #[serde(default)]
        ai_only: bool,
    },
    PinRosterEntry {
        channel: String,
        conversation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<PluginConversationKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_tag: Option<String>,
    },
    UnpinRosterEntry {
        channel: String,
        conversation_id: String,
    },
    TakeoverConversation {
        channel: String,
        conversation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<PluginConversationKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        visibility: Option<Visibility>,
    },
    ListPlugins,
    ReloadPlugins,
    EnablePlugin {
        plugin_id: String,
    },
    DisablePlugin {
        plugin_id: String,
    },
    SetPluginSecrets {
        plugin_id: String,
        secrets: BTreeMap<String, String>,
        #[serde(default)]
        merge: bool,
        #[serde(default)]
        enable: bool,
    },
    ClearPluginSecrets {
        plugin_id: String,
    },
    AuthStartPlugin {
        plugin_id: String,
        #[serde(default)]
        params: Value,
        #[serde(default)]
        enable: Option<bool>,
    },
    AuthPollPlugin {
        auth_session_id: String,
        #[serde(default)]
        params: Value,
        #[serde(default)]
        enable: Option<bool>,
    },
    AuthCancelPlugin {
        auth_session_id: String,
    },
    ListPluginActions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
    },
    InvokePluginAction {
        channel: String,
        action: String,
        #[serde(default)]
        params: Value,
        #[serde(default)]
        approved: bool,
    },
    RegisterActor {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        #[serde(default)]
        capabilities: Vec<String>,
        #[serde(default)]
        channels: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latency_ms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrency: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        available: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
    },
    ListActors,
    CreateGoal {
        description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        steps: Vec<GoalStepSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<GoalBudget>,
        #[serde(default)]
        auto_dispatch: bool,
    },
    ListGoals {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<GoalState>,
    },
    GetGoal {
        goal_id: String,
    },
    DispatchGoal {
        goal_id: String,
    },
    #[serde(alias = "goal.run", alias = "goal.advance", alias = "advance_goal")]
    RunGoal {
        goal_id: String,
    },
    CancelGoal {
        goal_id: String,
    },
    ClaimGoalStep {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_id: Option<String>,
    },
    ReportStepReceipt {
        goal_id: String,
        step_id: String,
        status: ReceiptStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outbound_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action_params: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
    },
    ResponderGet {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        contact_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
    },
    ResponderSetGlobal {
        harness: String,
        model: String,
        #[serde(default)]
        policy: ResponderPolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_auto_turns_per_min: Option<u32>,
    },
    ResponderSetTarget {
        scope: ResponderScope,
        channel: String,
        target_id: String,
        harness: String,
        model: String,
        #[serde(default)]
        policy: ResponderPolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_auto_turns_per_min: Option<u32>,
    },
    ResponderClearTarget {
        scope: ResponderScope,
        channel: String,
        target_id: String,
    },
    ResponderList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
    },
    #[serde(alias = "responder.events")]
    ResponderEvents {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub protocol_version: u32,
    pub request_id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl IpcResponse {
    pub fn ok(request_id: impl Into<String>, data: Value) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            ok: true,
            error_code: None,
            error_message: None,
            data: Some(data),
        }
    }

    pub fn err(
        request_id: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            ok: false,
            error_code: Some(code.into()),
            error_message: Some(message.into()),
            data: None,
        }
    }
}
