/**
 * emo-mobile shared JS bridge adapter (zero external frameworks).
 *
 * Routes identical JSON-RPC envelopes across all three mobile targets:
 *   1. iOS / Android  — Tauri v2 Mobile (`invoke("emo_mobile_dispatch", { requestJson })`)
 *   2. HarmonyOS NEXT — ArkWeb `javaScriptProxy` (`window.emoNative.dispatchJson(requestJson)`)
 *   3. Browser Preview — RAM-only in-memory preview fallback (NEVER uses localStorage/IndexedDB)
 */
(function (global) {
  "use strict";

  let nextRequestId = 1;

  function detectRuntime() {
    if (
      global.__TAURI__ &&
      global.__TAURI__.core &&
      typeof global.__TAURI__.core.invoke === "function"
    ) {
      return "tauri-mobile";
    }
    if (
      global.__TAURI_INTERNALS__ &&
      typeof global.__TAURI_INTERNALS__.invoke === "function"
    ) {
      return "tauri-mobile";
    }
    if (
      global.emoNative &&
      typeof global.emoNative.dispatchJson === "function"
    ) {
      return "harmonyos-arkweb";
    }
    return "preview-ram";
  }

  // Strictly RAM-only preview state when opened directly in a browser without native shell.
  // Sample avatars are tiny inline SVG data URIs (<= 32 KiB, strictly in RAM, never persisted).
  const PREVIEW_AVATAR_RELEASE =
    "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCA2NCA2NCI+PHJlY3Qgd2lkdGg9IjY0IiBoZWlnaHQ9IjY0IiBmaWxsPSIjMjU2M2ViIi8+PGNpcmNsZSBjeD0iMzIiIGN5PSIyNCIgcj0iMTEiIGZpbGw9IiNmZmYiLz48cGF0aCBkPSJNMTQgNTZjMy0xMSAzMy0xMSAzNiAwIiBmaWxsPSIjZmZmIi8+PC9zdmc+";
  const PREVIEW_AVATAR_OWNER =
    "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAzMiAzMiI+PHJlY3Qgd2lkdGg9IjMyIiBoZWlnaHQ9IjMyIiBmaWxsPSIjMTBiOTgxIi8+PGNpcmNsZSBjeD0iMTYiIGN5PSIxMyIgcj0iNSIgZmlsbD0iI2ZmZiIvPjxwYXRoIGQ9Ik03IDI4YzItNiAxNi02IDE4IDAiIGZpbGw9IiNmZmYiLz48L3N2Zz4=";
  const PREVIEW_AVATAR_OPS =
    "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCA2NCA2NCI+PHJlY3Qgd2lkdGg9IjY0IiBoZWlnaHQ9IjY0IiBmaWxsPSIjMTExNDE3Ii8+PHBhdGggZD0iTTE4IDQ2TDI2IDIwaDEybDggMjZoLTdsLTItN2gtMTBsLTIgN3oiIGZpbGw9IiMxMGI5ODEiLz48L3N2Zz4=";

  const previewState = {
    paired: false,
    session_id: null,
    connection_state: { state: "disconnected" },
    metadata: null,
    contacts: [
      {
        contact_id: "u_alice",
        channel_id: "feishu",
        channel_badge: "飞书",
        display_name: "Alice",
        avatar: PREVIEW_AVATAR_OWNER,
        owner_name: "Alice",
        owner_avatar: PREVIEW_AVATAR_OWNER,
      },
    ],
    roster: [
      {
        conversation_id: "conv-feishu-release",
        title: "Release Room",
        channel_id: "feishu",
        channel_badge: "飞书",
        source: "ai_takeover",
        ai_takeover: true,
        active_actor_id: "claude-code",
        auto_surfaced: true,
        unread_count: 1,
        pending_approvals: 1,
        last_activity_ms: Date.now() - 45000,
        last_preview: "Staged hotfix rollout confirmation awaiting your approval.",
        avatar: PREVIEW_AVATAR_RELEASE,
        owner_name: "Alice",
        owner_avatar: PREVIEW_AVATAR_OWNER,
      },
      {
        conversation_id: "conv-wecom-ops",
        title: "Ops Escalation",
        channel_id: "wecom",
        channel_badge: "企业微信",
        source: "ai_takeover",
        ai_takeover: true,
        active_actor_id: "codex",
        auto_surfaced: true,
        unread_count: 0,
        pending_approvals: 0,
        last_activity_ms: Date.now() - 180000,
        last_preview: "Canary metrics green across all regions.",
        avatar: PREVIEW_AVATAR_OPS,
        owner_name: "On-call Lead",
        owner_avatar: null,
      },
      {
        conversation_id: "conv-wechat-personal",
        title: "Design Sync",
        channel_id: "wechat",
        channel_badge: "微信",
        source: "manual",
        ai_takeover: false,
        active_actor_id: null,
        auto_surfaced: false,
        unread_count: 0,
        pending_approvals: 0,
        last_activity_ms: Date.now() - 600000,
        last_preview: "Mobile touch layout looks super clean.",
        avatar: null,
        owner_name: null,
        owner_avatar: null,
      },
    ],
    messages: {
      "conv-feishu-release": [
        {
          message_id: "m-1",
          conversation_id: "conv-feishu-release",
          channel_id: "feishu",
          sender_id: "u_alice",
          sender_name: "Alice",
          direction: "inbound",
          body: "Can we push v0.2.0-rc2 to staging once tests are green?",
          body_sha256: "preview-inbound-sha",
          timestamp_ms: Date.now() - 90000,
          actor_id: "claude-code",
        },
        {
          message_id: "m-2",
          conversation_id: "conv-feishu-release",
          channel_id: "feishu",
          sender_id: "claude-code",
          sender_name: "claude-code (AI)",
          direction: "outbound",
          body: "Prepared staging rollout reply — waiting for human approval.",
          body_sha256: "preview-outbound-sha",
          timestamp_ms: Date.now() - 45000,
          actor_id: "claude-code",
        },
      ],
      "conv-wecom-ops": [
        {
          message_id: "m-3",
          conversation_id: "conv-wecom-ops",
          channel_id: "wecom",
          sender_id: "u_ops",
          sender_name: "On-call Bot",
          direction: "inbound",
          body: "Canary metrics green across all regions.",
          body_sha256: "preview-wecom-sha",
          timestamp_ms: Date.now() - 180000,
          actor_id: "codex",
        },
      ],
      "conv-wechat-personal": [
        {
          message_id: "m-4",
          conversation_id: "conv-wechat-personal",
          channel_id: "wechat",
          sender_id: "u_design",
          sender_name: "Lin",
          direction: "inbound",
          body: "Mobile touch layout looks super clean.",
          body_sha256: "preview-wechat-sha",
          timestamp_ms: Date.now() - 600000,
          actor_id: null,
        },
      ],
    },
    approvals: [
      {
        approval_id: "appr-preview-1",
        conversation_id: "conv-feishu-release",
        channel_id: "feishu",
        channel_badge: "飞书",
        actor_id: "claude-code",
        recipient_label: "Release Room",
        draft_body: "All checks passed. Rolling out v0.2.0-rc2 to staging now.",
        body_sha256:
          "4f9c2b8f0a4e32f0a11c8a5e78c5d91b7c32a90e5b8c2a614422c79f2a4b6d01",
        created_at_ms: Date.now() - 30000,
        status: "pending",
        decided_at_ms: null,
      },
    ],
  };

  function dispatchPreview(req) {
    const { id, method, params = {} } = req;
    if (method === "state_snapshot") {
      const msgs = params.conversation_id
        ? previewState.messages[params.conversation_id] || []
        : [];
      const pending = previewState.approvals.filter(
        (a) => a.status === "pending"
      ).length;
      const totalMsgs = Object.values(previewState.messages).reduce(
        (acc, list) => acc + list.length,
        0
      );
      return {
        ok: true,
        id,
        result: {
          paired: previewState.paired,
          session_id: previewState.session_id,
          connection_state: previewState.connection_state,
          metadata: previewState.metadata,
          stats: {
            roster_count: previewState.roster.length,
            contact_count: previewState.contacts.length,
            live_message_count: totalMsgs,
            pending_approval_count: pending,
            total_approval_count: previewState.approvals.length,
            limits: {
              max_roster_entries: 256,
              max_messages_per_conversation: 200,
              max_total_messages: 2000,
              max_approvals: 128,
            },
            disk_body_bytes: 0,
            disk_avatar_bytes: 0,
          },
          roster: previewState.roster,
          contacts: previewState.contacts,
          messages: msgs,
          approvals: previewState.approvals,
        },
      };
    }
    if (method === "roster_filter") {
      const q = (params.query || "").trim().toLowerCase();
      const ch = (params.channel_id || "").trim().toLowerCase();
      const list = previewState.roster.filter((r) => {
        if (ch && ch !== "all" && r.channel_id.toLowerCase() !== ch) return false;
        if (params.ai_only && !r.ai_takeover) return false;
        if (params.pending_approvals_only && r.pending_approvals === 0)
          return false;
        if (
          q &&
          !r.title.toLowerCase().includes(q) &&
          !r.channel_badge.toLowerCase().includes(q) &&
          !(r.active_actor_id || "").toLowerCase().includes(q)
        ) {
          return false;
        }
        return true;
      });
      return { ok: true, id, result: { count: list.length, roster: list } };
    }
    if (method === "approval_decide") {
      const target = previewState.approvals.find(
        (a) => a.approval_id === params.approval_id
      );
      if (!target) {
        return {
          ok: false,
          id,
          error: { code: "approval_not_found", message: "approval not found" },
        };
      }
      if (target.status !== "pending") {
        return {
          ok: false,
          id,
          error: { code: "approval_replayed", message: "already decided" },
        };
      }
      if (
        params.decision === "approve" &&
        params.expected_body_sha256 !== target.body_sha256
      ) {
        return {
          ok: false,
          id,
          error: {
            code: "approval_binding_mismatch",
            message: "SHA-256 mismatch",
          },
        };
      }
      target.status = params.decision === "approve" ? "approved" : "rejected";
      target.decided_at_ms = Date.now();
      for (const r of previewState.roster) {
        if (r.conversation_id === target.conversation_id) {
          r.pending_approvals = previewState.approvals.filter(
            (a) =>
              a.conversation_id === r.conversation_id && a.status === "pending"
          ).length;
        }
      }
      return {
        ok: true,
        id,
        result: {
          receipt: {
            approval_id: target.approval_id,
            conversation_id: target.conversation_id,
            status: target.status,
            body_sha256: target.body_sha256,
            decided_at_ms: target.decided_at_ms,
          },
          encrypted_decision_frame: null,
        },
      };
    }
    if (method === "pair_parse") {
      if (!params.uri || !String(params.uri).startsWith("emo-pair://v1?")) {
        return {
          ok: false,
          id,
          error: {
            code: "pairing_invalid",
            message: "Expected emo-pair://v1?... URI",
          },
        };
      }
      const sp = new URLSearchParams(
        String(params.uri).slice("emo-pair://v1?".length)
      );
      return {
        ok: true,
        id,
        result: {
          version: 1,
          endpoint: sp.get("endpoint") || sp.get("host") || "",
          relay: sp.get("relay"),
          desktop_public_key_b64: sp.get("pk") || "",
          key_fingerprint: "preview-only-fp",
          pairing_code_len: (sp.get("code") || "").length,
        },
      };
    }
    if (method === "handshake_init") {
      previewState.paired = true;
      previewState.session_id = "preview-session-ram";
      previewState.connection_state = {
        state: "connected",
        session_id: previewState.session_id,
        last_heartbeat_ms: Date.now(),
        reconnect_count: 0,
      };
      previewState.metadata = {
        schema_version: 1,
        device_key_id: "preview-ram-device",
        desktop_endpoint: params.endpoint || "wss://localhost:7878/ws",
        desktop_key_fingerprint: "preview-only-fp",
        paired_at_ms: Date.now(),
      };
      return {
        ok: true,
        id,
        result: {
          session_id: previewState.session_id,
          connection_state: previewState.connection_state,
          desktop_key_fingerprint: "preview-only-fp",
          device_key_id: "preview-ram-device",
          endpoint: previewState.metadata.desktop_endpoint,
          e2ee_cipher: "X25519+HKDF-SHA256+ChaCha20-Poly1305 (Preview)",
        },
      };
    }
    if (method === "transport_status") {
      return {
        ok: true,
        id,
        result: {
          paired: previewState.paired,
          connected: previewState.connection_state.state === "connected",
          session_id: previewState.session_id,
          connection_state: previewState.connection_state,
        },
      };
    }
    if (method === "transport_heartbeat") {
      if (previewState.connection_state.state === "connected") {
        previewState.connection_state.last_heartbeat_ms = Date.now();
        return {
          ok: true,
          id,
          result: {
            alive: true,
            session_id: previewState.session_id,
            connection_state: previewState.connection_state,
          },
        };
      }
      return {
        ok: false,
        id,
        error: { code: "not_connected", message: "Not connected in preview" },
      };
    }
    if (method === "transport_reconnect") {
      previewState.paired = true;
      previewState.session_id = "preview-session-resumed";
      previewState.connection_state = {
        state: "connected",
        session_id: previewState.session_id,
        last_heartbeat_ms: Date.now(),
        reconnect_count:
          ((previewState.connection_state &&
            previewState.connection_state.reconnect_count) ||
            0) + 1,
      };
      return {
        ok: true,
        id,
        result: {
          connected: true,
          session_id: previewState.session_id,
          connection_state: previewState.connection_state,
        },
      };
    }
    if (method === "transport_disconnect") {
      previewState.connection_state = { state: "disconnected" };
      return {
        ok: true,
        id,
        result: {
          connected: false,
          disconnected: true,
          connection_state: previewState.connection_state,
        },
      };
    }
    if (method === "clear_memory") {
      previewState.roster = [];
      previewState.contacts = [];
      previewState.messages = {};
      previewState.approvals = [];
      previewState.paired = false;
      previewState.session_id = null;
      previewState.connection_state = { state: "disconnected" };
      if (!params.keep_pairing_metadata) {
        previewState.metadata = null;
      }
      return {
        ok: true,
        id,
        result: {
          cleared: true,
          disk_body_bytes: 0,
          disk_avatar_bytes: 0,
          connection_state: previewState.connection_state,
        },
      };
    }
    return {
      ok: false,
      id,
      error: {
        code: "unsupported_in_preview",
        message: "Method requires native Rust core: " + method,
      },
    };
  }

  async function dispatchRaw(requestObj) {
    const runtime = detectRuntime();
    const requestJson = JSON.stringify(requestObj);

    if (runtime === "tauri-mobile") {
      const invoke =
        global.__TAURI__ && global.__TAURI__.core
          ? global.__TAURI__.core.invoke
          : global.__TAURI_INTERNALS__.invoke;
      const raw = await invoke("emo_mobile_dispatch", { requestJson });
      return typeof raw === "string" ? JSON.parse(raw) : raw;
    }

    if (runtime === "harmonyos-arkweb") {
      const raw = global.emoNative.dispatchJson(requestJson);
      return typeof raw === "string" ? JSON.parse(raw) : raw;
    }

    return dispatchPreview(requestObj);
  }

  async function call(method, params) {
    const id = "m-" + nextRequestId++;
    const resp = await dispatchRaw({ id, method, params: params || {} });
    if (!resp || resp.ok !== true) {
      const code = (resp && resp.error && resp.error.code) || "bridge_error";
      const message =
        (resp && resp.error && resp.error.message) ||
        "Unknown mobile bridge error";
      const err = new Error(code + ": " + message);
      err.code = code;
      throw err;
    }
    return resp.result;
  }

  global.EmoMobileBridge = {
    detectRuntime,
    runtimeInfo: function () {
      return {
        platform: detectRuntime(),
        zeroDiskBody: true,
      };
    },
    call,
    pairParse: (uri, nowMs) => call("pair_parse", { uri, now_ms: nowMs }),
    handshakeInit: (params) => call("handshake_init", params),
    encryptFrame: (params) => call("encrypt_frame", params),
    decryptFrame: (params) => call("decrypt_frame", params),
    stateSnapshot: (conversationId) =>
      call("state_snapshot", { conversation_id: conversationId || null }),
    rosterFilter: (filter) => call("roster_filter", filter || {}),
    approvalDecide: (approvalId, decision, expectedBodySha256, emitEncrypted) =>
      call("approval_decide", {
        approval_id: approvalId,
        decision,
        expected_body_sha256: expectedBodySha256 || null,
        emit_encrypted_frame: Boolean(emitEncrypted),
      }),
    clearMemory: (keepPairingMetadata) =>
      call("clear_memory", {
        keep_pairing_metadata: Boolean(keepPairingMetadata),
      }),
    syncApply: (batch) => call("sync_apply", batch),
    exportMetadata: () => call("export_metadata", {}),
    transportConnect: (params) => call("transport_connect", params || {}),
    transportStatus: () => call("transport_status", {}),
    transportHeartbeat: (autoReconnect) =>
      call("transport_heartbeat", {
        now_ms: Date.now(),
        auto_reconnect: autoReconnect !== false,
      }),
    transportReconnect: (params) =>
      call("transport_reconnect", Object.assign({ now_ms: Date.now() }, params || {})),
    transportDisconnect: () => call("transport_disconnect", {}),
  };
})(window);
