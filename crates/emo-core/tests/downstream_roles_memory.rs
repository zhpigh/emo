use std::time::Instant;

#[cfg(unix)]
use emo_core::execute_local_cli;
use emo_core::{
    ApiDialect, ContextAssemblyRequest, ContextBudget, DEFAULT_BOT_ID, DEFAULT_BOT_NAME,
    DownstreamEngineSpec, EngineKind, ExecutionRequest, ExternalBotBridgeDescriptor,
    MAX_FACT_SUMMARY_CHARS, MemoryCategory, MemoryDistiller, MemoryItem, MemoryLayer,
    MemorySourceKind, MemoryStatus, RamTurn, RoleKind, RoleLifecycle, RoleOrchestrator,
    RoleReplyPolicy, RoleSpec, assemble_context, build_cli_invocation, build_external_api_request,
    detect_local_clis_in_path, parse_external_api_response,
};
use zeroize::Zeroizing;

fn mk_cli_engine(provider: &str, cmd: &str, model_override: Option<&str>) -> DownstreamEngineSpec {
    DownstreamEngineSpec {
        id: format!("eng_{provider}"),
        name: format!("Test {provider}"),
        kind: EngineKind::LocalCli,
        provider: provider.into(),
        command_or_endpoint: cmd.into(),
        model_override: model_override.map(ToString::to_string),
        api_key_ref: None,
        enabled: true,
        is_default: true,
        timeout_ms: 5_000,
    }
}

fn mk_api_engine(
    provider: &str,
    endpoint: &str,
    model_override: Option<&str>,
) -> DownstreamEngineSpec {
    DownstreamEngineSpec {
        id: format!("eng_{provider}"),
        name: format!("API {provider}"),
        kind: EngineKind::ExternalApi,
        provider: provider.into(),
        command_or_endpoint: endpoint.into(),
        model_override: model_override.map(ToString::to_string),
        api_key_ref: Some(format!("keychain:emo/{provider}")),
        enabled: true,
        is_default: false,
        timeout_ms: 10_000,
    }
}

fn mk_memory(
    id: &str,
    layer: MemoryLayer,
    owner_id: &str,
    fact_key: &str,
    fact_summary: &str,
    importance: u8,
    updated_at_ms: i64,
) -> MemoryItem {
    MemoryItem {
        id: id.into(),
        account_id: "local".into(),
        layer,
        owner_id: owner_id.into(),
        category: MemoryCategory::Fact,
        fact_key: fact_key.into(),
        fact_summary: fact_summary.into(),
        tags: vec!["general".into()],
        confidence: 0.9,
        importance,
        source_kind: MemorySourceKind::AiExtracted,
        status: MemoryStatus::Active,
        expires_at_ms: None,
        hit_count: 1,
        created_at_ms: updated_at_ms,
        updated_at_ms,
    }
}

#[test]
fn local_cli_path_auto_detection_finds_installed_binaries() {
    let dir = tempfile::tempdir().unwrap();
    for bin in ["claude", "codex", "gemini", "opencode"] {
        let p = dir.path().join(bin);
        std::fs::write(&p, "#!/bin/sh\necho ok\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    // Non-executable file should be skipped on Unix.
    let non_exec = dir.path().join("deepseek");
    std::fs::write(&non_exec, "not executable").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    let found = detect_local_clis_in_path(Some(dir.path().as_os_str()));
    let providers: Vec<&str> = found.iter().map(|c| c.provider.as_str()).collect();
    assert!(providers.contains(&"claude-code"));
    assert!(providers.contains(&"codex"));
    assert!(providers.contains(&"gemini"));
    assert!(providers.contains(&"opencode"));
    #[cfg(unix)]
    assert!(!providers.contains(&"deepseek-cli"));
}

#[test]
fn cli_invocation_auto_follows_default_model_when_override_is_none() {
    let req = ExecutionRequest {
        system_context: "[Role] emo 助理".into(),
        user_input: Zeroizing::new("帮我草拟回复".into()),
        max_output_tokens: Some(256),
        temperature: None,
    };

    let claude_auto = mk_cli_engine("claude-code", "claude", None);
    let plan_auto = build_cli_invocation(&claude_auto, &req).unwrap();
    assert_eq!(plan_auto.args, vec!["-p"]);
    assert_eq!(plan_auto.effective_model, None);

    let claude_override = mk_cli_engine("claude-code", "claude", Some("claude-sonnet-4-5"));
    let plan_override = build_cli_invocation(&claude_override, &req).unwrap();
    assert_eq!(
        plan_override.args,
        vec!["-p", "--model", "claude-sonnet-4-5"]
    );
    assert_eq!(
        plan_override.effective_model.as_deref(),
        Some("claude-sonnet-4-5")
    );

    let codex_auto = mk_cli_engine("codex", "codex", None);
    let codex_plan = build_cli_invocation(&codex_auto, &req).unwrap();
    assert_eq!(codex_plan.args, vec!["exec", "-"]);
}

#[cfg(unix)]
#[test]
fn local_cli_headless_execution_and_timeout_guard() {
    let dir = tempfile::tempdir().unwrap();
    let echo_script = dir.path().join("fake-cli");
    std::fs::write(&echo_script, "#!/bin/sh\ncat\n").unwrap();
    let slow_script = dir.path().join("slow-cli");
    std::fs::write(&slow_script, "#!/bin/sh\nsleep 5\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&echo_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let req = ExecutionRequest {
        system_context: "[Role] emo 助理".into(),
        user_input: Zeroizing::new("PING_HEADLESS_OK".into()),
        max_output_tokens: None,
        temperature: None,
    };

    let spec = mk_cli_engine("custom", echo_script.to_str().unwrap(), None);
    let plan = build_cli_invocation(&spec, &req).unwrap();
    let resp = execute_local_cli(&plan).unwrap();
    assert!(resp.output_text.contains("PING_HEADLESS_OK"));

    let mut slow_spec = mk_cli_engine("custom", slow_script.to_str().unwrap(), None);
    slow_spec.timeout_ms = 80;
    let slow_plan = build_cli_invocation(&slow_spec, &req).unwrap();
    let err = execute_local_cli(&slow_plan).unwrap_err();
    assert_eq!(err.code(), "circuit_broken");
}

#[test]
fn external_api_builders_redact_keys_and_parse_openai_and_anthropic_responses() {
    let secret_key = "sk-test-never-log-this-secret-99999";
    let req = ExecutionRequest {
        system_context: "[Role] emo 助理".into(),
        user_input: Zeroizing::new("总结一下重点".into()),
        max_output_tokens: Some(512),
        temperature: Some(0.2),
    };

    // 1. OpenAI-compatible request + redaction check
    let openai = mk_api_engine(
        "openai",
        "https://api.openai.com/v1/chat/completions",
        Some("gpt-4.1-mini"),
    );
    let http_req = build_external_api_request(&openai, &req, Some(secret_key)).unwrap();
    assert_eq!(http_req.dialect, ApiDialect::OpenAiCompatible);
    let dbg_out = format!("{http_req:?}");
    assert!(!dbg_out.contains(secret_key));
    assert!(dbg_out.contains("[REDACTED]"));

    let openai_resp = parse_external_api_response(
        ApiDialect::OpenAiCompatible,
        r#"{"model":"gpt-4.1-mini","choices":[{"message":{"content":"重点如下：周五评审。"}}],"usage":{"prompt_tokens":42,"completion_tokens":12}}"#,
        &openai.id,
        &openai.provider,
        120,
    )
    .unwrap();
    assert_eq!(openai_resp.output_text.as_str(), "重点如下：周五评审。");
    assert_eq!(openai_resp.input_tokens, Some(42));
    assert_eq!(openai_resp.output_tokens, Some(12));

    // 2. Anthropic Messages request + redaction check
    let anthropic = mk_api_engine(
        "anthropic",
        "https://api.anthropic.com/v1/messages",
        Some("claude-sonnet-4-20250514"),
    );
    let anth_req = build_external_api_request(&anthropic, &req, Some(secret_key)).unwrap();
    assert_eq!(anth_req.dialect, ApiDialect::AnthropicMessages);
    let anth_dbg = format!("{anth_req:?}");
    assert!(!anth_dbg.contains(secret_key));
    assert!(anth_dbg.contains("[REDACTED]"));

    let anth_resp = parse_external_api_response(
        ApiDialect::AnthropicMessages,
        r#"{"model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"收到，已整理结论。"}],"usage":{"input_tokens":50,"output_tokens":15}}"#,
        &anthropic.id,
        &anthropic.provider,
        95,
    )
    .unwrap();
    assert_eq!(anth_resp.output_text.as_str(), "收到，已整理结论。");
    assert_eq!(anth_resp.input_tokens, Some(50));
    assert_eq!(anth_resp.output_tokens, Some(15));

    // 3. Loopback HTTP allowed for Ollama; non-loopback plaintext HTTP rejected.
    let ollama = mk_api_engine(
        "ollama",
        "http://127.0.0.1:11434/v1/chat/completions",
        Some("qwen2.5"),
    );
    assert!(build_external_api_request(&ollama, &req, None).is_ok());

    let insecure = mk_api_engine(
        "openai",
        "http://api.example.com/v1/chat/completions",
        Some("gpt-4o-mini"),
    );
    assert!(build_external_api_request(&insecure, &req, Some(secret_key)).is_err());

    // 4. External Bot bridge validation
    let bridge = ExternalBotBridgeDescriptor {
        bridge_id: "orca-main".into(),
        provider: "orca-bot".into(),
        endpoint_or_socket: "/tmp/orca.sock".into(),
        capabilities: vec!["delegate".into(), "summarize".into()],
        supports_streaming: true,
        supports_memory_rollup: true,
    };
    assert!(bridge.validate().is_ok());
}

#[test]
fn role_orchestrator_supports_default_bot_ephemeral_rollup_and_persistent_agent() {
    let mut orch = RoleOrchestrator::with_default_bot();
    let bot = orch.default_bot().unwrap();
    assert_eq!(bot.id, DEFAULT_BOT_ID);
    assert_eq!(bot.name, DEFAULT_BOT_NAME);

    // Register a custom bot bound to a specific engine.
    let sales_bot = RoleSpec {
        id: "bot_sales".into(),
        name: "商务助理".into(),
        role_kind: RoleKind::Bot,
        lifecycle: RoleLifecycle::Persistent,
        parent_bot_id: None,
        engine_id: Some("eng_claude".into()),
        mission: "跟进客户报价与会议纪要".into(),
        reply_policy: RoleReplyPolicy::RequireApproval,
        is_default_bot: false,
    };
    orch.register_role(sales_bot).unwrap();

    // 1. Spawn an EPHEMERAL worker Agent under bot_sales.
    let ephemeral_worker = RoleSpec {
        id: "agent_tmp_research".into(),
        name: "临时调研 Worker".into(),
        role_kind: RoleKind::Agent,
        lifecycle: RoleLifecycle::Ephemeral,
        parent_bot_id: Some("bot_sales".into()),
        engine_id: None,
        mission: "调研客户所在行业最新招标动态".into(),
        reply_policy: RoleReplyPolicy::ManualOnly,
        is_default_bot: false,
    };
    let task_id = orch
        .spawn_child_agent(
            "local",
            "bot_sales",
            ephemeral_worker,
            Some("ent_zhang".into()),
            "调研张总公司招标节奏",
            1_700_000_000_000,
        )
        .unwrap();
    orch.append_ephemeral_note(&task_id, "临时草稿：找到3份公开公告".into())
        .unwrap();

    let candidates = MemoryDistiller::parse_llm_json(
        r#"```json
        [
          {"layer":"role","category":"lesson","fact_key":"rfp_checklist","fact_summary":"查客户招标优先看季度采购公告与预算口径","importance":4},
          {"layer":"entity","category":"fact","fact_key":"q3_procurement","fact_summary":"张总公司 Q3 启动新一轮采购招标","importance":5,"ttl_days":90}
        ]
        ```"#,
        10,
    )
    .unwrap();

    let outcome = orch
        .complete_agent_task(&task_id, &candidates, false, 1_700_000_010_000)
        .unwrap();
    assert!(outcome.ephemeral_context_cleared);
    assert!(
        orch.get_task(&task_id)
            .unwrap()
            .ephemeral_working_notes
            .is_empty()
    );
    assert_eq!(outcome.rolled_up_memories.len(), 2);

    // Ephemeral agent's Role-layer learning MUST roll up into parent Bot (`bot_sales`)!
    let role_mem = outcome
        .rolled_up_memories
        .iter()
        .find(|m| m.layer == MemoryLayer::Role)
        .unwrap();
    assert_eq!(role_mem.owner_id, "bot_sales");
    assert_eq!(role_mem.source_kind, MemorySourceKind::AgentRollup);

    // 2. Spawn a PERSISTENT specialist Agent: retains its own Role memory & inherits parent engine.
    let legal_agent = RoleSpec {
        id: "agent_legal".into(),
        name: "法务审查专员".into(),
        role_kind: RoleKind::Agent,
        lifecycle: RoleLifecycle::Persistent,
        parent_bot_id: Some("bot_sales".into()),
        engine_id: None,
        mission: "审查合同违约与知识产权条款".into(),
        reply_policy: RoleReplyPolicy::ManualOnly,
        is_default_bot: false,
    };
    let task2 = orch
        .spawn_child_agent(
            "local",
            "bot_sales",
            legal_agent,
            Some("ent_zhang".into()),
            "审查主协议 SLA 条款",
            1_700_000_020_000,
        )
        .unwrap();
    assert_eq!(
        orch.resolve_engine_id("agent_legal", Some("eng_default")),
        Some("eng_claude")
    );

    // Incognito entity must drop Entity-layer learnings during completion!
    let outcome2 = orch
        .complete_agent_task(&task2, &candidates, true, 1_700_000_030_000)
        .unwrap();
    assert_eq!(outcome2.rolled_up_memories.len(), 1);
    assert_eq!(outcome2.rolled_up_memories[0].layer, MemoryLayer::Role);
    assert_eq!(outcome2.rolled_up_memories[0].owner_id, "agent_legal");
}

#[test]
fn memory_distiller_rejects_raw_transcripts_enforces_280_cap_and_overwrites_conflicts() {
    let long_clean =
        "这是一条非常详细的单行决策说明，用于验证系统在面对超长非对话内容时自动截断到280字符以内。"
            .repeat(12);
    let raw_llm = serde_json::json!([
        {
            "layer": "entity",
            "category": "decision",
            "fact_key": "Meeting Time",
            "fact_summary": "周三下午3点开会",
            "importance": 4
        },
        {
            "layer": "entity",
            "category": "decision",
            "fact_key": "meeting_time",
            "fact_summary": "改期到周五上午10点开会",
            "importance": 5
        },
        {
            "layer": "entity",
            "category": "fact",
            "fact_key": "bad_transcript_multiline",
            "fact_summary": "User: 你好\nAssistant: 你好，有什么可以帮您？",
            "importance": 3
        },
        {
            "layer": "entity",
            "category": "fact",
            "fact_key": "bad_transcript_inline",
            "fact_summary": "User: 什么时候开会？ Assistant: 周五上午10点。",
            "importance": 3
        },
        {
            "layer": "user_self",
            "category": "preference",
            "fact_key": "long_pref",
            "fact_summary": long_clean,
            "importance": 3
        }
    ])
    .to_string();

    let parsed = MemoryDistiller::parse_llm_json(&raw_llm, 10).unwrap();
    // Transcripts rejected, duplicate fact_key collapsed to latest, long_clean rejected (>420 chars dump guard).
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].fact_key, "meeting_time");
    assert_eq!(parsed[0].fact_summary, "改期到周五上午10点开会");

    // 320-char single-line non-transcript is cleanly truncated to <= 280 chars.
    let moderately_long = "a".repeat(320);
    let raw_mod = serde_json::json!([{
        "layer": "user_self",
        "category": "preference",
        "fact_key": "style_rule",
        "fact_summary": moderately_long,
        "importance": 3
    }])
    .to_string();
    let parsed_mod = MemoryDistiller::parse_llm_json(&raw_mod, 10).unwrap();
    assert_eq!(parsed_mod.len(), 1);
    assert!(parsed_mod[0].fact_summary.chars().count() <= MAX_FACT_SUMMARY_CHARS);

    // Conflict-overwrite in RAM replaces existing fact_key in place.
    let mut store_vec = MemoryDistiller::materialize_for_upsert(
        &parsed,
        "local",
        DEFAULT_BOT_ID,
        Some("ent_zhang"),
        false,
        MemorySourceKind::AiExtracted,
        1_700_000_000_000,
    );
    let updated_candidate = MemoryDistiller::parse_llm_json(
        r#"[{"layer":"entity","category":"decision","fact_key":"meeting_time","fact_summary":"最终确认周五下午2点腾讯会议","importance":5}]"#,
        5,
    )
    .unwrap();
    let incoming = MemoryDistiller::materialize_for_upsert(
        &updated_candidate,
        "local",
        DEFAULT_BOT_ID,
        Some("ent_zhang"),
        false,
        MemorySourceKind::HumanEdit,
        1_700_000_099_000,
    );
    let report = MemoryDistiller::apply_conflict_overwrite(&mut store_vec, incoming);
    assert_eq!(report.inserted, 0);
    assert_eq!(report.updated, 1);
    assert_eq!(store_vec.len(), 1);
    assert_eq!(store_vec[0].fact_summary, "最终确认周五下午2点腾讯会议");
}

#[test]
fn context_assembler_respects_incognito_cross_channel_aliases_and_deduplication() {
    let now = 1_700_000_100_000;
    let memories = vec![
        mk_memory(
            "u1",
            MemoryLayer::UserSelf,
            "local",
            "reply_style",
            "对外回复保持简洁专业，优先列要点",
            5,
            now - 1_000,
        ),
        mk_memory(
            "r1",
            MemoryLayer::Role,
            DEFAULT_BOT_ID,
            "approval_guard",
            "涉及报价或合同承诺必须先交由用户审批",
            5,
            now - 1_000,
        ),
        mk_memory(
            "e_wx",
            MemoryLayer::Entity,
            "wechat:wxid_zhang",
            "deck_format",
            "张总喜欢 PDF 版本方案",
            4,
            now - 5_000,
        ),
        mk_memory(
            "e_fs",
            MemoryLayer::Entity,
            "feishu:ou_zhang",
            "budget_cap",
            "张总项目预算上限 50 万",
            5,
            now - 2_000,
        ),
        // Duplicate summary via entity_id should be deduplicated cleanly.
        mk_memory(
            "e_dup",
            MemoryLayer::Entity,
            "ent_zhang",
            "deck_format_alias",
            "张总喜欢 PDF 版本方案",
            3,
            now - 8_000,
        ),
    ];
    let aliases = vec!["wechat:wxid_zhang".into(), "feishu:ou_zhang".into()];
    let ram_turns = vec![RamTurn::new(
        "张总",
        Some("email".into()),
        now - 500,
        "请把最新 PDF 报价方案发我邮箱",
    )];
    let budget = ContextBudget::default();

    // Normal mode: sees cross-channel WeChat + Feishu facts deduplicated.
    let normal = assemble_context(
        &ContextAssemblyRequest {
            account_id: "local",
            role_id: DEFAULT_BOT_ID,
            role_name: DEFAULT_BOT_NAME,
            role_mission: "默认通用助理",
            entity_id: Some("ent_zhang"),
            entity_display_name: Some("张总"),
            entity_aliases: &aliases,
            entity_incognito: false,
            query_text: "张总 PDF 报价 预算",
            memories: &memories,
            ram_recent_turns: &ram_turns,
            now_ms: now,
        },
        &budget,
    );
    assert_eq!(normal.selected_user_memory_ids.len(), 1);
    assert_eq!(normal.selected_role_memory_ids.len(), 1);
    assert_eq!(normal.selected_entity_memory_ids.len(), 2); // deduplicated from 3 -> 2
    assert_eq!(normal.selected_ram_turns, 1);
    assert!(normal.est_tokens <= budget.max_est_tokens);
    assert!(normal.prompt_block.contains("50 万"));

    // Incognito mode: 0 persisted entity memories returned!
    let incog = assemble_context(
        &ContextAssemblyRequest {
            account_id: "local",
            role_id: DEFAULT_BOT_ID,
            role_name: DEFAULT_BOT_NAME,
            role_mission: "默认通用助理",
            entity_id: Some("ent_zhang"),
            entity_display_name: Some("张总"),
            entity_aliases: &aliases,
            entity_incognito: true,
            query_text: "张总 PDF 报价 预算",
            memories: &memories,
            ram_recent_turns: &ram_turns,
            now_ms: now,
        },
        &budget,
    );
    assert!(incog.entity_incognito_applied);
    assert!(incog.selected_entity_memory_ids.is_empty());
    assert!(!incog.prompt_block.contains("50 万"));
    assert!(!incog.prompt_block.contains("[Entity:"));
}

#[test]
fn o1_context_assembler_stays_fast_and_token_bounded_at_5000_memories_and_5000_turns() {
    let now = 1_700_000_500_000;
    let mut memories = Vec::with_capacity(5_000);

    // Populate 5,000 realistic mixed-layer cognitive memories.
    for i in 0..5_000usize {
        let (layer, owner) = match i % 3 {
            0 => (MemoryLayer::UserSelf, "local"),
            1 => (MemoryLayer::Role, DEFAULT_BOT_ID),
            _ => (MemoryLayer::Entity, "ent_zhang"),
        };
        memories.push(mk_memory(
            &format!("m_{i}"),
            layer,
            owner,
            &format!("topic_key_{i}"),
            &format!("历史归档事实编号 {i}：日常项目协作常规背景记录与里程碑状态"),
            ((i % 5) + 1) as u8,
            now - ((i as i64) * 60_000),
        ));
    }

    // Plant one high-relevance needle memory buried deep in the 5,000 items.
    memories[4_321] = mk_memory(
        "needle_quote_friday",
        MemoryLayer::Entity,
        "ent_zhang",
        "friday_kubernetes_quote",
        "张总要求周五上午10点前交付 Kubernetes 私有化部署报价单，上限 80 万",
        5,
        now - 1_000,
    );

    // Populate 5,000 RAM historical turns (simulating an ultra-long 5,000-message chat).
    let mut ram_turns = Vec::with_capacity(5_000);
    for i in 0..5_000usize {
        ram_turns.push(RamTurn::new(
            if i % 2 == 0 { "张总" } else { "我" },
            Some("feishu".into()),
            now - ((5_000 - i) as i64) * 1_000,
            format!("第 {i} 轮聊天消息：讨论项目排期、接口联调以及测试环境部署细节"),
        ));
    }

    let budget = ContextBudget::default();
    let req = ContextAssemblyRequest {
        account_id: "local",
        role_id: DEFAULT_BOT_ID,
        role_name: DEFAULT_BOT_NAME,
        role_mission: "默认通用助理，处理跨渠道沟通与记忆",
        entity_id: Some("ent_zhang"),
        entity_display_name: Some("张总"),
        entity_aliases: &[],
        entity_incognito: false,
        query_text: "周五 Kubernetes 私有化部署报价单",
        memories: &memories,
        ram_recent_turns: &ram_turns,
        now_ms: now,
    };

    // Warm up once, then measure across 10 iterations for a rock-solid latency reading.
    let _warmup = assemble_context(&req, &budget);
    let t0 = Instant::now();
    let mut last = None;
    for _ in 0..10 {
        last = Some(assemble_context(&req, &budget));
    }
    let avg_us = t0.elapsed().as_micros() / 10;
    let assembled = last.unwrap();
    eprintln!(
        "[O(1) context assembly 5000 memories + 5000 turns] avg={}us, est_tokens={}/{}, chars={}/{}",
        avg_us,
        assembled.est_tokens,
        budget.max_est_tokens,
        assembled.total_chars,
        budget.max_total_chars
    );

    // 1. Strict O(1) output bounds MUST hold.
    assert!(
        assembled.est_tokens <= budget.max_est_tokens,
        "est_tokens {} exceeded budget {}",
        assembled.est_tokens,
        budget.max_est_tokens
    );
    assert!(
        assembled.total_chars <= budget.max_total_chars,
        "total_chars {} exceeded budget {}",
        assembled.total_chars,
        budget.max_total_chars
    );
    assert_eq!(assembled.scanned_memories, 5_000);
    // O(1) tail slice: only inspects the last `max_ram_turns` turns, never all 5,000!
    assert_eq!(assembled.scanned_ram_turns, budget.max_ram_turns);
    assert!(assembled.selected_ram_turns <= budget.max_ram_turns);

    // 2. Needle memory must be surfaced right at the top of Entity memory!
    assert!(
        assembled
            .selected_entity_memory_ids
            .contains(&"needle_quote_friday".to_string()),
        "needle memory was not selected from 5,000 memories!"
    );
    assert!(
        assembled
            .prompt_block
            .contains("Kubernetes 私有化部署报价单")
    );

    // 3. Latency check: < 15ms in unoptimized debug builds, < 2ms in release builds.
    let max_allowed_us: u128 = if cfg!(debug_assertions) {
        15_000
    } else {
        2_000
    };
    assert!(
        avg_us < max_allowed_us,
        "O(1) context assembly avg latency {avg_us}us exceeded limit {max_allowed_us}us"
    );

    // 4. Ultra-tight custom token budget (180 tokens) is also strictly obeyed.
    let tight = ContextBudget {
        max_est_tokens: 180,
        max_total_chars: 500,
        ..ContextBudget::default()
    };
    let tight_out = assemble_context(&req, &tight);
    assert!(tight_out.est_tokens <= tight.max_est_tokens);
    assert!(tight_out.total_chars <= tight.max_total_chars);
}
