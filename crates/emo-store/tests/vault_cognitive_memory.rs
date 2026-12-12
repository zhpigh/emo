use emo_store::{
    CognitiveMemoryRecord, DEFAULT_ACCOUNT_ID, DEFAULT_BOT_ID, DEFAULT_BOT_NAME,
    DownstreamEngineKind, DownstreamEngineRecord, EntityIdentityRecord, EntityKind, FactStore,
    MemoryCategory, MemoryLayer, MemorySourceKind, MemoryStatus, RoleKind, RoleLifecycle,
    RoleProfileRecord, RoleReplyPolicy, StoreError, decrypt_vault_payload,
};

fn sample_engine(account_id: &str, id: &str, is_default: bool) -> DownstreamEngineRecord {
    DownstreamEngineRecord {
        account_id: account_id.into(),
        id: id.into(),
        name: format!("Engine {id}"),
        kind: DownstreamEngineKind::LocalCli,
        provider: "claude-code".into(),
        command_or_endpoint: "claude".into(),
        model_override: None,
        api_key_ref: None,
        enabled: true,
        is_default,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
    }
}

fn sample_memory(
    account_id: &str,
    id: &str,
    layer: MemoryLayer,
    owner_id: &str,
    fact_key: &str,
    fact_summary: &str,
    updated_at_ms: i64,
) -> CognitiveMemoryRecord {
    CognitiveMemoryRecord {
        account_id: account_id.into(),
        id: id.into(),
        layer,
        owner_id: owner_id.into(),
        category: MemoryCategory::Fact,
        fact_key: fact_key.into(),
        fact_summary: fact_summary.into(),
        tags: vec!["work".into()],
        confidence: 0.92,
        importance: 4,
        source_kind: MemorySourceKind::AiExtracted,
        status: MemoryStatus::Active,
        expires_at_ms: None,
        hit_count: 0,
        created_at_ms: updated_at_ms,
        updated_at_ms,
    }
}

#[test]
fn ensure_default_bot_seeds_zero_friction_assistant_idempotently() {
    let store = FactStore::open_in_memory().unwrap();
    let bot1 = store
        .ensure_default_bot(DEFAULT_ACCOUNT_ID, 1_700_000_000_000)
        .unwrap();
    assert_eq!(bot1.id, DEFAULT_BOT_ID);
    assert_eq!(bot1.name, DEFAULT_BOT_NAME);
    assert_eq!(bot1.role_kind, RoleKind::Bot);
    assert_eq!(bot1.lifecycle, RoleLifecycle::Persistent);
    assert!(bot1.is_default_bot);
    assert_eq!(bot1.reply_policy, RoleReplyPolicy::RequireApproval);

    // Calling again returns the same persisted bot without duplicating.
    let bot2 = store
        .ensure_default_bot(DEFAULT_ACCOUNT_ID, 1_700_000_005_000)
        .unwrap();
    assert_eq!(bot1, bot2);
    assert_eq!(
        store
            .list_role_profiles(DEFAULT_ACCOUNT_ID, Some(RoleKind::Bot))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn engine_rejects_plaintext_api_keys_and_enforces_single_default() {
    let store = FactStore::open_in_memory().unwrap();
    let mut bad = sample_engine("local", "eng_openai", true);
    bad.kind = DownstreamEngineKind::ExternalApi;
    bad.provider = "openai".into();
    bad.command_or_endpoint = "https://api.openai.com/v1/chat/completions".into();
    bad.api_key_ref = Some("sk-live-secret-plaintext-key-12345".into());

    let err = store.upsert_downstream_engine(&bad).unwrap_err();
    assert!(matches!(err, StoreError::InvalidReference(_)));

    bad.api_key_ref = Some("keychain:emo/openai_default".into());
    store.upsert_downstream_engine(&bad).unwrap();

    let eng2 = sample_engine("local", "eng_claude", true);
    store.upsert_downstream_engine(&eng2).unwrap();

    let openai = store
        .get_downstream_engine("local", "eng_openai")
        .unwrap()
        .unwrap();
    let claude = store
        .get_downstream_engine("local", "eng_claude")
        .unwrap()
        .unwrap();
    assert!(!openai.is_default);
    assert!(claude.is_default);
    assert_eq!(
        store
            .get_default_downstream_engine("local")
            .unwrap()
            .unwrap()
            .id,
        "eng_claude"
    );
}

#[test]
fn conflict_overwrite_updates_fact_key_in_place_without_duplicates() {
    let store = FactStore::open_in_memory().unwrap();

    let v1 = sample_memory(
        "local",
        "mem_1",
        MemoryLayer::Entity,
        "ent_zhang",
        "Product Review Meeting Time",
        "周三下午3点和张总开产品评审会",
        1_700_000_000_000,
    );
    let saved1 = store.upsert_cognitive_memory(&v1).unwrap();
    assert_eq!(saved1.fact_key, "product_review_meeting_time");

    // Newer fact with equivalent fact_key overwrites cleanly in place!
    let v2 = sample_memory(
        "local",
        "mem_2",
        MemoryLayer::Entity,
        "ent_zhang",
        "  product   review meeting time ",
        "评审会改期到周五上午10点，张总参会",
        1_700_000_050_000,
    );
    let saved2 = store.upsert_cognitive_memory(&v2).unwrap();
    assert_eq!(saved2.id, "mem_1"); // preserves original row identity
    assert_eq!(saved2.fact_key, "product_review_meeting_time");
    assert_eq!(saved2.fact_summary, "评审会改期到周五上午10点，张总参会");
    assert_eq!(saved2.updated_at_ms, 1_700_000_050_000);

    let all = store
        .list_cognitive_memories("local", Some(MemoryLayer::Entity), Some("ent_zhang"), None)
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].fact_summary, "评审会改期到周五上午10点，张总参会");
}

#[test]
fn expired_commitments_decay_and_archive_cleanly() {
    let store = FactStore::open_in_memory().unwrap();
    let now = 1_700_000_100_000;

    let mut expiring = sample_memory(
        "local",
        "mem_commit_1",
        MemoryLayer::Entity,
        "ent_zhang",
        "q4_quote_followup",
        "承诺周五前发给张总 Q4 报价单",
        now - 10_000,
    );
    expiring.category = MemoryCategory::Commitment;
    expiring.expires_at_ms = Some(now - 1_000);
    store.upsert_cognitive_memory(&expiring).unwrap();

    let mut permanent = sample_memory(
        "local",
        "mem_pref_1",
        MemoryLayer::Entity,
        "ent_zhang",
        "comm_style",
        "张总偏好先给结论再给背景数据",
        now - 10_000,
    );
    permanent.category = MemoryCategory::Preference;
    permanent.expires_at_ms = None;
    store.upsert_cognitive_memory(&permanent).unwrap();

    let archived_count = store.archive_expired_memories("local", now).unwrap();
    assert_eq!(archived_count, 1);

    let active = store
        .list_cognitive_memories(
            "local",
            Some(MemoryLayer::Entity),
            Some("ent_zhang"),
            Some(MemoryStatus::Active),
        )
        .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, "mem_pref_1");

    let archived = store
        .list_cognitive_memories(
            "local",
            Some(MemoryLayer::Entity),
            Some("ent_zhang"),
            Some(MemoryStatus::Archived),
        )
        .unwrap();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].id, "mem_commit_1");
}

#[test]
fn incognito_entity_blocks_writes_and_returns_zero_memories() {
    let store = FactStore::open_in_memory().unwrap();
    let now = 1_700_000_000_000;

    let entity = EntityIdentityRecord {
        account_id: "local".into(),
        entity_id: "ent_secret_vip".into(),
        display_name: "法务顾问".into(),
        entity_kind: EntityKind::Person,
        incognito: true,
        created_at_ms: now,
        updated_at_ms: now,
    };
    store.upsert_entity_identity(&entity).unwrap();
    store
        .link_entity_channel("local", "ent_secret_vip", "wechat", "wxid_vip_01", now)
        .unwrap();

    // Direct write by entity_id is blocked.
    let direct_mem = sample_memory(
        "local",
        "m_incog_1",
        MemoryLayer::Entity,
        "ent_secret_vip",
        "contract_clause",
        "法务条款草案",
        now,
    );
    assert!(matches!(
        store.upsert_cognitive_memory(&direct_mem),
        Err(StoreError::IncognitoBlocked(_))
    ));

    // Write via linked channel:external_id alias is also blocked.
    let alias_mem = sample_memory(
        "local",
        "m_incog_2",
        MemoryLayer::Entity,
        "wechat:wxid_vip_01",
        "contract_clause_2",
        "另一条敏感信息",
        now,
    );
    assert!(matches!(
        store.upsert_cognitive_memory(&alias_mem),
        Err(StoreError::IncognitoBlocked(_))
    ));

    assert!(
        store
            .load_memories_for_entity("local", "ent_secret_vip", now)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .load_memories_for_entity("local", "wechat:wxid_vip_01", now)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn cross_channel_entity_merge_retains_memory_across_wechat_feishu_email() {
    let store = FactStore::open_in_memory().unwrap();
    let now = 1_700_000_000_000;

    let zhang = EntityIdentityRecord {
        account_id: "local".into(),
        entity_id: "ent_zhang".into(),
        display_name: "张总".into(),
        entity_kind: EntityKind::Person,
        incognito: false,
        created_at_ms: now,
        updated_at_ms: now,
    };
    store.upsert_entity_identity(&zhang).unwrap();
    store
        .link_entity_channel("local", "ent_zhang", "wechat", "wxid_zhang", now)
        .unwrap();
    store
        .link_entity_channel("local", "ent_zhang", "feishu", "ou_zhang_99", now)
        .unwrap();
    store
        .link_entity_channel("local", "ent_zhang", "email", "zhang@example.com", now)
        .unwrap();

    // Fact learned on WeChat is canonicalized to ent_zhang.
    let m1 = sample_memory(
        "local",
        "m_wx",
        MemoryLayer::Entity,
        "wechat:wxid_zhang",
        "preferred_deck_format",
        "张总喜欢 PDF 版本方案而不是 PPT",
        now,
    );
    let saved1 = store.upsert_cognitive_memory(&m1).unwrap();
    assert_eq!(saved1.owner_id, "ent_zhang");

    // Fact learned on Feishu is also canonicalized to ent_zhang.
    let m2 = sample_memory(
        "local",
        "m_fs",
        MemoryLayer::Entity,
        "feishu:ou_zhang_99",
        "budget_cap",
        "本项目预算上限 50 万",
        now + 1_000,
    );
    store.upsert_cognitive_memory(&m2).unwrap();

    // Querying from Email (or any Bot / Engine) sees 100% of 张总's cross-channel memory!
    let email_view = store
        .load_memories_for_entity("local", "email:zhang@example.com", now + 2_000)
        .unwrap();
    assert_eq!(email_view.len(), 2);
    let keys: Vec<&str> = email_view.iter().map(|m| m.fact_key.as_str()).collect();
    assert!(keys.contains(&"preferred_deck_format"));
    assert!(keys.contains(&"budget_cap"));

    // Resolving any channel address yields the same unified entity.
    assert_eq!(
        store
            .resolve_entity_by_channel("local", "email", "zhang@example.com")
            .unwrap()
            .unwrap()
            .entity_id,
        "ent_zhang"
    );
}

#[test]
fn account_isolation_and_local_account_merge_on_first_login() {
    let store = FactStore::open_in_memory().unwrap();
    let now = 1_700_000_000_000;

    // Account A (local) accumulates engines, default bot, entity, and memories.
    store
        .upsert_downstream_engine(&sample_engine("local", "eng_cli", true))
        .unwrap();
    store.ensure_default_bot("local", now).unwrap();
    store
        .upsert_entity_identity(&EntityIdentityRecord {
            account_id: "local".into(),
            entity_id: "ent_lin".into(),
            display_name: "林经理".into(),
            entity_kind: EntityKind::Person,
            incognito: false,
            created_at_ms: now,
            updated_at_ms: now,
        })
        .unwrap();
    store
        .link_entity_channel("local", "ent_lin", "feishu", "ou_lin", now)
        .unwrap();
    store
        .upsert_cognitive_memory(&sample_memory(
            "local",
            "m_self_1",
            MemoryLayer::UserSelf,
            "local",
            "reply_tone",
            "我平时对外回复偏好简洁专业、不带多余表情",
            now,
        ))
        .unwrap();
    store
        .upsert_cognitive_memory(&sample_memory(
            "local",
            "m_ent_1",
            MemoryLayer::Entity,
            "ent_lin",
            "weekly_sync",
            "林经理每周一上午汇总进度",
            now,
        ))
        .unwrap();

    // Account B (another user) has separate records and MUST NOT see Account A's records.
    store
        .upsert_role_profile(&RoleProfileRecord {
            account_id: "acct_b".into(),
            id: "bot_sales".into(),
            name: "销售助理".into(),
            role_kind: RoleKind::Bot,
            lifecycle: RoleLifecycle::Persistent,
            parent_bot_id: None,
            engine_id: None,
            mission: "负责销售线索跟进".into(),
            reply_policy: RoleReplyPolicy::RequireApproval,
            is_default_bot: true,
            created_at_ms: now,
            updated_at_ms: now,
        })
        .unwrap();
    store
        .upsert_cognitive_memory(&sample_memory(
            "acct_b",
            "m_b_1",
            MemoryLayer::UserSelf,
            "acct_b",
            "reply_tone",
            "Account B prefers friendly casual tone",
            now,
        ))
        .unwrap();

    // Strict isolation checks before merge:
    assert_eq!(store.list_downstream_engines("acct_b").unwrap().len(), 0);
    assert_eq!(store.list_entity_identities("acct_b").unwrap().len(), 0);
    let b_mems = store
        .list_cognitive_memories("acct_b", None, None, None)
        .unwrap();
    assert_eq!(b_mems.len(), 1);
    assert_eq!(
        b_mems[0].fact_summary,
        "Account B prefers friendly casual tone"
    );

    // User signs into Google account `google:sub_12345`: local data merges cleanly!
    let report = store
        .merge_local_account_into("google:sub_12345", now + 5_000)
        .unwrap();
    assert_eq!(report.engines_merged, 1);
    assert_eq!(report.roles_merged, 1);
    assert_eq!(report.entities_merged, 1);
    assert_eq!(report.links_merged, 1);
    assert_eq!(report.memories_merged, 2);

    // Local bucket is cleanly emptied, target account owns everything including rewritten user_self owner_id.
    assert!(
        store
            .list_cognitive_memories("local", None, None, None)
            .unwrap()
            .is_empty()
    );
    let self_mems = store
        .list_cognitive_memories(
            "google:sub_12345",
            Some(MemoryLayer::UserSelf),
            Some("google:sub_12345"),
            None,
        )
        .unwrap();
    assert_eq!(self_mems.len(), 1);
    assert_eq!(self_mems[0].fact_key, "reply_tone");

    // Account B remains completely unaffected.
    assert_eq!(
        store
            .list_cognitive_memories("acct_b", None, None, None)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn encrypted_vault_export_and_decrypt_protects_plaintext_and_rejects_wrong_key() {
    let store = FactStore::open_in_memory().unwrap();
    let now = 1_700_000_000_000;
    let canary_fact = "UNIQUE_COGNITIVE_FACT_CANARY_98765";

    store.ensure_default_bot("google:u1", now).unwrap();
    store
        .upsert_cognitive_memory(&sample_memory(
            "google:u1",
            "m_e2ee",
            MemoryLayer::UserSelf,
            "google:u1",
            "canary_pref",
            canary_fact,
            now,
        ))
        .unwrap();

    let key = [0x42u8; 32];
    let wrong_key = [0x24u8; 32];
    let env = store
        .export_encrypted_vault_payload("google:u1", &key, now)
        .unwrap();

    // Plaintext fact must never appear in serialized encrypted envelope.
    let env_json = serde_json::to_string(&env).unwrap();
    assert!(!env_json.contains(canary_fact));

    // Wrong key fails AEAD authentication.
    assert!(matches!(
        decrypt_vault_payload(&env, &wrong_key),
        Err(StoreError::Crypto(_))
    ));

    // Correct key restores exact snapshot and imports cleanly into a fresh vault.
    let snapshot = decrypt_vault_payload(&env, &key).unwrap();
    assert_eq!(snapshot.memories.len(), 1);
    assert_eq!(snapshot.memories[0].fact_summary, canary_fact);

    let fresh = FactStore::open_in_memory().unwrap();
    let imported = fresh
        .import_vault_snapshot("google:u1", &snapshot, now + 100)
        .unwrap();
    assert_eq!(imported.roles_merged, 1);
    assert_eq!(imported.memories_merged, 1);
}

#[test]
fn rejects_raw_chat_transcript_dumps_and_overlong_summaries() {
    let store = FactStore::open_in_memory().unwrap();
    let now = 1_700_000_000_000;

    let transcript = sample_memory(
        "local",
        "m_bad_1",
        MemoryLayer::Entity,
        "ent_1",
        "chat_dump",
        "User: hello\nAssistant: hi there",
        now,
    );
    assert!(matches!(
        store.upsert_cognitive_memory(&transcript),
        Err(StoreError::InvalidReference(_))
    ));

    let too_long = sample_memory(
        "local",
        "m_bad_2",
        MemoryLayer::Entity,
        "ent_1",
        "long_dump",
        &"字".repeat(281),
        now,
    );
    assert!(matches!(
        store.upsert_cognitive_memory(&too_long),
        Err(StoreError::InvalidReference(_))
    ));
}

#[test]
fn merge_entities_and_incognito_purge_behave_cleanly() {
    let store = FactStore::open_in_memory().unwrap();
    let now = 1_700_000_000_000;

    for (eid, name) in [("ent_a", "张总(微信)"), ("ent_b", "张总(飞书)")] {
        store
            .upsert_entity_identity(&EntityIdentityRecord {
                account_id: "local".into(),
                entity_id: eid.into(),
                display_name: name.into(),
                entity_kind: EntityKind::Person,
                incognito: false,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .unwrap();
    }
    store
        .link_entity_channel("local", "ent_a", "wechat", "wxid_a", now)
        .unwrap();
    store
        .link_entity_channel("local", "ent_b", "feishu", "ou_b", now)
        .unwrap();

    store
        .upsert_cognitive_memory(&sample_memory(
            "local",
            "ma1",
            MemoryLayer::Entity,
            "ent_a",
            "meeting_day",
            "周三开会",
            now,
        ))
        .unwrap();
    store
        .upsert_cognitive_memory(&sample_memory(
            "local",
            "mb1",
            MemoryLayer::Entity,
            "ent_b",
            "meeting_day",
            "改到周五开会",
            now + 5_000,
        ))
        .unwrap();

    store
        .merge_entities("local", "ent_a", "ent_b", now + 6_000)
        .unwrap();
    assert!(
        store
            .get_entity_identity("local", "ent_b")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .resolve_entity_by_channel("local", "feishu", "ou_b")
            .unwrap()
            .unwrap()
            .entity_id,
        "ent_a"
    );
    let merged_mems = store
        .load_memories_for_entity("local", "ent_a", now + 7_000)
        .unwrap();
    assert_eq!(merged_mems.len(), 1);
    assert_eq!(merged_mems[0].fact_summary, "改到周五开会");

    // Enabling incognito with purge_existing = true wipes persisted entity memories.
    assert!(
        store
            .set_entity_incognito("local", "ent_a", true, true, now + 8_000)
            .unwrap()
    );
    assert!(
        store
            .list_cognitive_memories("local", Some(MemoryLayer::Entity), Some("ent_a"), None)
            .unwrap()
            .is_empty()
    );
}
