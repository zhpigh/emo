use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use emo_mobile_core::{
    CryptoError, EncryptedFrame, EncryptedSession, FrameDirection, IncomingApprovalInput,
    IncomingMessageInput, MOBILE_TRANSPORT_AAD, MessageDirection, MobileEngine, PairingError,
    RosterFilter, RosterSource, SessionRole, StateLimits, X25519Keypair, canonical_channel_badge,
    compute_key_fingerprint, decode_public_key, emo_mobile_disk_body_bytes,
    emo_mobile_dispatch_json, emo_mobile_free_string, emo_mobile_parse_pairing_uri,
    emo_mobile_version, encode_avatar_data_uri, format_pairing_uri, parse_pairing_uri,
    read_metadata_only_file, sha256_hex, write_metadata_only_file,
};
use serde_json::{Value, json};
use std::ffi::{CStr, CString};

fn call_engine(engine: &mut MobileEngine, method: &str, params: Value) -> Value {
    let req = json!({
        "id": "req-1",
        "method": method,
        "params": params,
    });
    let raw = engine.handle_bridge_request(&req.to_string());
    serde_json::from_str(&raw).expect("bridge always returns valid JSON")
}

#[test]
fn pairing_uri_parse_validate_and_reject_malformed() {
    let desktop_kp = X25519Keypair::generate();
    let pk = desktop_kp.public_bytes();
    let fp = compute_key_fingerprint(&pk);

    let uri = format_pairing_uri(
        "wss://192.168.1.42:7878/ws",
        &pk,
        "EMO-9X4K-7P2Q",
        Some("wss://relay.example.net/v1"),
        Some("mac-studio-01"),
        Some(1_900_000_000_000),
    )
    .expect("format pairing URI");

    let parsed = parse_pairing_uri(&uri, Some(1_800_000_000_000)).expect("valid URI parses");
    assert_eq!(parsed.version, 1);
    assert_eq!(parsed.endpoint, "wss://192.168.1.42:7878/ws");
    assert_eq!(parsed.relay.as_deref(), Some("wss://relay.example.net/v1"));
    assert_eq!(parsed.desktop_public_key, pk);
    assert_eq!(parsed.key_fingerprint, fp);
    assert_eq!(parsed.device_id.as_deref(), Some("mac-studio-01"));

    // Preview must never serialize the raw pairing_code.
    let preview_json = serde_json::to_string(&parsed.to_preview()).unwrap();
    assert!(!preview_json.contains("EMO-9X4K-7P2Q"));

    // Expired URI must be rejected.
    let expired_err = parse_pairing_uri(&uri, Some(1_900_000_000_001)).unwrap_err();
    assert!(matches!(expired_err, PairingError::Expired { .. }));

    // Wrong fingerprint must be rejected.
    let bad_fp_uri = format!("{uri}&fp=0000-0000-0000-0000");
    assert!(matches!(
        parse_pairing_uri(&bad_fp_uri, None),
        Err(PairingError::FingerprintMismatch { .. })
    ));

    // Disallowed scheme (javascript:) and cleartext relay must be rejected.
    assert!(matches!(
        parse_pairing_uri(
            &format!(
                "emo-pair://v1?endpoint=javascript://alert(1)&pk={}&code=ABCDEF12",
                desktop_kp.public_b64()
            ),
            None
        ),
        Err(PairingError::InvalidEndpoint(_, _))
    ));
    assert!(matches!(
        parse_pairing_uri(
            &format!(
                "emo-pair://v1?endpoint=wss://host:7878&relay=ws://plain-relay&pk={}&code=ABCDEF12",
                desktop_kp.public_b64()
            ),
            None
        ),
        Err(PairingError::InvalidEndpoint(_, _))
    ));

    // All-zero public key must be rejected.
    let zero_pk = URL_SAFE_NO_PAD.encode([0u8; 32]);
    assert!(matches!(
        parse_pairing_uri(
            &format!("emo-pair://v1?endpoint=wss://host:7878&pk={zero_pk}&code=ABCDEF12"),
            None
        ),
        Err(PairingError::InvalidPublicKey(_))
    ));

    // Duplicate parameter must be rejected.
    assert!(matches!(
        parse_pairing_uri(
            &format!(
                "emo-pair://v1?endpoint=wss://a&endpoint=wss://b&pk={}&code=ABCDEF12",
                desktop_kp.public_b64()
            ),
            None
        ),
        Err(PairingError::DuplicateParam(_))
    ));
}

#[test]
fn full_bidirectional_e2ee_session_mobile_and_desktop() {
    let desktop_kp = X25519Keypair::generate();
    let pairing_code = "PAIR-2026-SECURE-77";
    let uri = format_pairing_uri(
        "wss://192.168.10.5:7878/mobile",
        &desktop_kp.public_bytes(),
        pairing_code,
        None,
        Some("desk-alpha"),
        Some(2_000_000_000_000),
    )
    .unwrap();

    // Mobile side executes pair_parse -> handshake_init via unified JSON-RPC bridge.
    let mut mobile = MobileEngine::default();
    let parsed = call_engine(
        &mut mobile,
        "pair_parse",
        json!({ "uri": uri, "now_ms": 1_750_000_000_000u64 }),
    );
    assert_eq!(parsed["ok"], true);
    assert_eq!(
        parsed["result"]["endpoint"],
        "wss://192.168.10.5:7878/mobile"
    );

    let hs = call_engine(
        &mut mobile,
        "handshake_init",
        json!({ "now_ms": 1_750_000_000_500u64, "device_key_id": "ios-iphone16-01" }),
    );
    assert_eq!(hs["ok"], true);
    let mobile_pub_b64 = hs["result"]["mobile_public_key_b64"].as_str().unwrap();
    let mobile_session_id = hs["result"]["session_id"].as_str().unwrap();
    let mobile_pub_bytes: [u8; 32] = URL_SAFE_NO_PAD
        .decode(mobile_pub_b64)
        .unwrap()
        .try_into()
        .unwrap();

    // Simulated desktop derives the symmetric session from its own secret + mobile public key.
    let mut desktop_session = EncryptedSession::derive(
        &desktop_kp,
        mobile_pub_bytes,
        pairing_code,
        SessionRole::Desktop,
    )
    .expect("desktop derives matching session");
    assert_eq!(desktop_session.session_id(), mobile_session_id);

    // 1) Mobile -> Desktop encrypted frame.
    let m2d_resp = call_engine(
        &mut mobile,
        "encrypt_frame",
        json!({
            "payload": { "type": "hello", "client": "emo-ios" },
            "aad": "sync-v1"
        }),
    );
    assert_eq!(m2d_resp["ok"], true);
    let m2d_frame: EncryptedFrame =
        serde_json::from_value(m2d_resp["result"]["frame"].clone()).unwrap();
    assert_eq!(m2d_frame.direction, FrameDirection::MobileToDesktop);
    assert_eq!(m2d_frame.seq, 0);

    let pt = desktop_session
        .decrypt(&m2d_frame, b"sync-v1")
        .expect("desktop decrypts mobile frame");
    let decoded: Value = serde_json::from_slice(&pt).unwrap();
    assert_eq!(decoded["client"], "emo-ios");

    // Exact replay on desktop must fail closed.
    let replay_err = desktop_session.decrypt(&m2d_frame, b"sync-v1").unwrap_err();
    assert!(matches!(replay_err, CryptoError::ReplayedFrame(0)));

    // 2) Desktop -> Mobile encrypted sync frame with apply_sync=true.
    let sync_payload = json!({
        "messages": [
            {
                "message_id": "msg-101",
                "conversation_id": "conv-feishu-01",
                "conversation_title": "Release Room",
                "channel_id": "feishu",
                "sender_id": "u_alice",
                "sender_name": "Alice",
                "direction": "inbound",
                "body": "Please approve the hotfix rollout.",
                "timestamp_ms": 1_750_000_001_000u64,
                "actor_id": "claude-code",
                "ai_takeover": true,
                "auto_surface": true
            }
        ]
    });
    let d2m_frame = desktop_session
        .encrypt(sync_payload.to_string().as_bytes(), b"sync-v1")
        .expect("desktop encrypts sync payload");
    assert_eq!(d2m_frame.direction, FrameDirection::DesktopToMobile);

    let dec_resp = call_engine(
        &mut mobile,
        "decrypt_frame",
        json!({
            "frame": d2m_frame,
            "aad": "sync-v1",
            "apply_sync": true
        }),
    );
    assert_eq!(dec_resp["ok"], true);
    assert_eq!(dec_resp["result"]["sync_applied"], true);

    // Confirm synced message auto-surfaced into RAM roster.
    let snap = call_engine(
        &mut mobile,
        "state_snapshot",
        json!({ "conversation_id": "conv-feishu-01" }),
    );
    assert_eq!(snap["result"]["roster"].as_array().unwrap().len(), 1);
    assert_eq!(snap["result"]["roster"][0]["channel_badge"], "飞书");
    assert_eq!(snap["result"]["roster"][0]["ai_takeover"], true);
    assert_eq!(snap["result"]["roster"][0]["auto_surfaced"], true);
    assert_eq!(
        snap["result"]["messages"][0]["body"],
        "Please approve the hotfix rollout."
    );
}

#[test]
fn e2ee_rejects_tampering_wrong_key_aad_reflection_and_replay() {
    let mobile_kp = X25519Keypair::generate();
    let desktop_kp = X25519Keypair::generate();
    let wrong_kp = X25519Keypair::generate();
    let code = "CODE-8844-ZZ";

    let mut mobile_sess = EncryptedSession::derive(
        &mobile_kp,
        desktop_kp.public_bytes(),
        code,
        SessionRole::Mobile,
    )
    .unwrap();
    let mut desktop_sess = EncryptedSession::derive(
        &desktop_kp,
        mobile_kp.public_bytes(),
        code,
        SessionRole::Desktop,
    )
    .unwrap();
    let mut wrong_key_sess = EncryptedSession::derive(
        &wrong_kp,
        mobile_kp.public_bytes(),
        code,
        SessionRole::Desktop,
    )
    .unwrap();
    let mut wrong_code_sess = EncryptedSession::derive(
        &desktop_kp,
        mobile_kp.public_bytes(),
        "CODE-WRONG-99",
        SessionRole::Desktop,
    )
    .unwrap();

    let frame = mobile_sess.encrypt(b"sensitive message", b"ctx-1").unwrap();

    // Reflection attack: feeding mobile's own outgoing frame back to mobile.
    assert!(matches!(
        mobile_sess.decrypt(&frame, b"ctx-1"),
        Err(CryptoError::DirectionMismatch)
    ));

    // Wrong peer key or wrong pairing code fails session verification.
    assert!(matches!(
        wrong_key_sess.decrypt(&frame, b"ctx-1"),
        Err(CryptoError::SessionMismatch)
    ));
    assert!(matches!(
        wrong_code_sess.decrypt(&frame, b"ctx-1"),
        Err(CryptoError::SessionMismatch)
    ));

    // Wrong AAD fails Poly1305 authentication.
    assert!(matches!(
        desktop_sess.decrypt(&frame, b"ctx-tampered"),
        Err(CryptoError::AuthenticationFailed)
    ));

    // Bit-flipped ciphertext fails Poly1305 authentication AND must not poison replay window.
    let mut tampered = frame.clone();
    let mut raw_ct = URL_SAFE_NO_PAD.decode(&tampered.ciphertext_b64).unwrap();
    raw_ct[0] ^= 0x01;
    tampered.ciphertext_b64 = URL_SAFE_NO_PAD.encode(raw_ct);
    assert!(matches!(
        desktop_sess.decrypt(&tampered, b"ctx-1"),
        Err(CryptoError::AuthenticationFailed)
    ));

    // Untampered original frame still decrypts cleanly after failed tamper attempt.
    let ok_pt = desktop_sess.decrypt(&frame, b"ctx-1").unwrap();
    assert_eq!(ok_pt.as_slice(), b"sensitive message");

    // Replaying the accepted frame now fails.
    assert!(matches!(
        desktop_sess.decrypt(&frame, b"ctx-1"),
        Err(CryptoError::ReplayedFrame(0))
    ));

    // Out-of-order delivery (seq 2 before seq 1) works within sliding window, then both replays fail.
    let f1 = mobile_sess.encrypt(b"one", b"").unwrap();
    let f2 = mobile_sess.encrypt(b"two", b"").unwrap();
    assert_eq!(desktop_sess.decrypt(&f2, b"").unwrap().as_slice(), b"two");
    assert_eq!(desktop_sess.decrypt(&f1, b"").unwrap().as_slice(), b"one");
    assert!(matches!(
        desktop_sess.decrypt(&f1, b""),
        Err(CryptoError::ReplayedFrame(1))
    ));
}

#[test]
fn roster_auto_surface_wecom_wechat_separation_and_bounded_caps() {
    let mut engine = MobileEngine::new(StateLimits {
        max_roster_entries: 3,
        max_messages_per_conversation: 2,
        max_total_messages: 4,
        max_approvals: 4,
    });

    // Separate channel badges for wecom ("企业微信") vs wechat ("微信").
    assert_eq!(canonical_channel_badge("wecom"), "企业微信");
    assert_eq!(canonical_channel_badge("wechat"), "微信");

    // Uncurated inbound message without ai_takeover or auto_surface stays out of roster.
    engine.state_mut().push_message(IncomingMessageInput {
        message_id: "m-hidden".into(),
        conversation_id: "conv-hidden".into(),
        conversation_title: Some("Noise Chat".into()),
        channel_id: "wechat".into(),
        sender_id: "s1".into(),
        sender_name: "Bob".into(),
        direction: MessageDirection::Inbound,
        body: "background chatter".into(),
        timestamp_ms: 1000,
        actor_id: None,
        ai_takeover: Some(false),
        auto_surface: Some(false),
        conversation_avatar: None,
        owner_name: None,
        owner_avatar: None,
    });
    assert_eq!(
        engine.state().filter_roster(&RosterFilter::default()).len(),
        0
    );

    // AI takeover on WeCom auto-surfaces with source=ai_takeover and 企业微信 badge.
    engine.state_mut().push_message(IncomingMessageInput {
        message_id: "m-wecom-1".into(),
        conversation_id: "conv-wecom".into(),
        conversation_title: Some("Ops WeCom".into()),
        channel_id: "wecom".into(),
        sender_id: "u1".into(),
        sender_name: "Alice".into(),
        direction: MessageDirection::Inbound,
        body: "Alert 1".into(),
        timestamp_ms: 2000,
        actor_id: Some("codex".into()),
        ai_takeover: Some(true),
        auto_surface: None,
        conversation_avatar: None,
        owner_name: None,
        owner_avatar: None,
    });

    // Personal WeChat manual conversation remains distinct from WeCom.
    engine.state_mut().push_message(IncomingMessageInput {
        message_id: "m-wechat-1".into(),
        conversation_id: "conv-wechat".into(),
        conversation_title: Some("Personal WeChat".into()),
        channel_id: "wechat".into(),
        sender_id: "u2".into(),
        sender_name: "Carol".into(),
        direction: MessageDirection::Inbound,
        body: "Dinner tonight?".into(),
        timestamp_ms: 2500,
        actor_id: None,
        ai_takeover: Some(false),
        auto_surface: Some(true),
        conversation_avatar: None,
        owner_name: None,
        owner_avatar: None,
    });

    let wecom_only = call_engine(
        &mut engine,
        "roster_filter",
        json!({ "channel_id": "wecom" }),
    );
    assert_eq!(wecom_only["result"]["count"], 1);
    assert_eq!(wecom_only["result"]["roster"][0]["channel_id"], "wecom");
    assert_eq!(
        wecom_only["result"]["roster"][0]["channel_badge"],
        "企业微信"
    );
    assert_eq!(wecom_only["result"]["roster"][0]["source"], "ai_takeover");
    assert_eq!(
        engine.state().filter_roster(&RosterFilter {
            channel_id: Some("wecom".into()),
            ..Default::default()
        })[0]
            .source,
        RosterSource::AiTakeover
    );

    let wechat_only = call_engine(
        &mut engine,
        "roster_filter",
        json!({ "channel_id": "wechat" }),
    );
    assert_eq!(wechat_only["result"]["count"], 1);
    assert_eq!(wechat_only["result"]["roster"][0]["channel_badge"], "微信");

    let ai_only = call_engine(&mut engine, "roster_filter", json!({ "ai_only": true }));
    assert_eq!(ai_only["result"]["count"], 1);
    assert_eq!(
        ai_only["result"]["roster"][0]["conversation_id"],
        "conv-wecom"
    );

    // Push 3 messages into conv-wecom and verify per-conversation ring cap (2) is strictly enforced.
    for i in 2..=4 {
        engine.state_mut().push_message(IncomingMessageInput {
            message_id: format!("m-wecom-{i}"),
            conversation_id: "conv-wecom".into(),
            conversation_title: Some("Ops WeCom".into()),
            channel_id: "wecom".into(),
            sender_id: "u1".into(),
            sender_name: "Alice".into(),
            direction: MessageDirection::Inbound,
            body: format!("Alert {i}"),
            timestamp_ms: 2000 + i * 100,
            actor_id: Some("codex".into()),
            ai_takeover: Some(true),
            auto_surface: None,
            conversation_avatar: None,
            owner_name: None,
            owner_avatar: None,
        });
    }
    let snap = engine.state().snapshot(Some("conv-wecom"));
    assert_eq!(snap.messages.len(), 2);
    assert_eq!(snap.messages[0].message_id, "m-wecom-3");
    assert_eq!(snap.messages[1].message_id, "m-wecom-4");
    assert_eq!(snap.stats.disk_body_bytes, 0);
}

#[test]
fn approval_binding_single_use_and_encrypted_decision_emission() {
    let desktop_kp = X25519Keypair::generate();
    let code = "APPR-CODE-9090";
    let uri = format_pairing_uri(
        "wss://10.0.0.8:7878/ws",
        &desktop_kp.public_bytes(),
        code,
        None,
        None,
        None,
    )
    .unwrap();

    let mut engine = MobileEngine::default();
    let hs = call_engine(&mut engine, "handshake_init", json!({ "uri": uri }));
    let mobile_pub: [u8; 32] = URL_SAFE_NO_PAD
        .decode(hs["result"]["mobile_public_key_b64"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let mut desktop_sess =
        EncryptedSession::derive(&desktop_kp, mobile_pub, code, SessionRole::Desktop).unwrap();

    let draft_text = "Confirmed: deploying v2.4.1 to staging now.";
    let expected_sha = sha256_hex(draft_text);

    engine.state_mut().push_approval(IncomingApprovalInput {
        approval_id: "appr-42".into(),
        conversation_id: "conv-ding-01".into(),
        conversation_title: Some("Deploy Channel".into()),
        channel_id: "dingtalk".into(),
        actor_id: "claude-code".into(),
        recipient_label: "Release Group".into(),
        draft_body: draft_text.into(),
        created_at_ms: 1_750_000_010_000,
    });

    // Missing hash fails closed.
    let missing = call_engine(
        &mut engine,
        "approval_decide",
        json!({ "approval_id": "appr-42", "decision": "approve" }),
    );
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"]["code"], "missing_binding_hash");

    // Wrong hash fails closed.
    let bad_sha = call_engine(
        &mut engine,
        "approval_decide",
        json!({
            "approval_id": "appr-42",
            "decision": "approve",
            "expected_body_sha256": "deadbeef"
        }),
    );
    assert_eq!(bad_sha["ok"], false);
    assert_eq!(bad_sha["error"]["code"], "approval_binding_mismatch");

    // Exact SHA succeeds and emits an encrypted decision frame verifiable by desktop.
    let ok = call_engine(
        &mut engine,
        "approval_decide",
        json!({
            "approval_id": "appr-42",
            "decision": "approve",
            "expected_body_sha256": expected_sha,
            "decided_at_ms": 1_750_000_020_000u64,
            "emit_encrypted_frame": true
        }),
    );
    assert_eq!(ok["ok"], true);
    assert_eq!(ok["result"]["receipt"]["status"], "approved");

    let enc_frame: EncryptedFrame =
        serde_json::from_value(ok["result"]["encrypted_decision_frame"].clone()).unwrap();
    let decrypted = desktop_sess
        .decrypt(&enc_frame, b"approval_decision")
        .expect("desktop decrypts approval decision frame");
    let dec_val: Value = serde_json::from_slice(&decrypted).unwrap();
    assert_eq!(dec_val["receipt"]["approval_id"], "appr-42");
    assert_eq!(dec_val["receipt"]["status"], "approved");

    // Replay attempt fails closed.
    let replay = call_engine(
        &mut engine,
        "approval_decide",
        json!({
            "approval_id": "appr-42",
            "decision": "reject"
        }),
    );
    assert_eq!(replay["ok"], false);
    assert_eq!(replay["error"]["code"], "approval_replayed");
}

#[test]
fn c_abi_ffi_round_trip_and_safety() {
    // Version string is valid non-empty UTF-8.
    let ver = unsafe { CStr::from_ptr(emo_mobile_version()) }
        .to_str()
        .unwrap();
    assert_eq!(ver, env!("CARGO_PKG_VERSION"));
    assert_eq!(ver, "0.3.0");

    // Null pointer handled safely without crashing.
    let null_resp_ptr = unsafe { emo_mobile_dispatch_json(std::ptr::null()) };
    assert!(!null_resp_ptr.is_null());
    let null_resp: Value =
        serde_json::from_str(unsafe { CStr::from_ptr(null_resp_ptr) }.to_str().unwrap()).unwrap();
    unsafe { emo_mobile_free_string(null_resp_ptr) };
    assert_eq!(null_resp["ok"], false);
    assert_eq!(null_resp["error"]["code"], "null_pointer");

    // Null free is a safe no-op.
    unsafe { emo_mobile_free_string(std::ptr::null_mut()) };

    // Valid C-ABI JSON round-trip: clear_memory -> state_snapshot.
    let clear_req = CString::new(r#"{"id":7,"method":"clear_memory","params":{}}"#).unwrap();
    let clear_ptr = unsafe { emo_mobile_dispatch_json(clear_req.as_ptr()) };
    let clear_val: Value =
        serde_json::from_str(unsafe { CStr::from_ptr(clear_ptr) }.to_str().unwrap()).unwrap();
    unsafe { emo_mobile_free_string(clear_ptr) };
    assert_eq!(clear_val["ok"], true);
    assert_eq!(clear_val["id"], 7);
    assert_eq!(clear_val["result"]["cleared"], true);

    let snap_req = CString::new(r#"{"id":8,"method":"state_snapshot","params":{}}"#).unwrap();
    let snap_ptr = unsafe { emo_mobile_dispatch_json(snap_req.as_ptr()) };
    let snap_val: Value =
        serde_json::from_str(unsafe { CStr::from_ptr(snap_ptr) }.to_str().unwrap()).unwrap();
    unsafe { emo_mobile_free_string(snap_ptr) };
    assert_eq!(snap_val["ok"], true);
    assert_eq!(snap_val["result"]["stats"]["disk_body_bytes"], 0);
    assert_eq!(emo_mobile_disk_body_bytes(), 0);

    // Direct C-ABI pairing URI validator must never leak raw pairing code.
    let kp = X25519Keypair::generate();
    let sample_uri = format_pairing_uri(
        "tcp://192.168.1.10:9876",
        &kp.public_bytes(),
        "FFI-CODE-123456",
        None,
        Some("mac-ios-test"),
        None,
    )
    .unwrap();
    let uri_c = CString::new(sample_uri).unwrap();
    let parse_ptr = unsafe { emo_mobile_parse_pairing_uri(uri_c.as_ptr(), 0) };
    let parse_raw = unsafe { CStr::from_ptr(parse_ptr) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { emo_mobile_free_string(parse_ptr) };
    assert!(!parse_raw.contains("FFI-CODE-123456"));
    let parse_val: Value = serde_json::from_str(&parse_raw).unwrap();
    assert_eq!(parse_val["ok"], true);
    assert_eq!(parse_val["result"]["endpoint"], "tcp://192.168.1.10:9876");
}

#[test]
fn zero_disk_body_and_memory_wipe_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_path = dir.path().join("device_metadata.json");

    let desktop_kp = X25519Keypair::generate();
    let sentinel_code = "SECRET-PAIR-CODE-987654";
    let sentinel_inbound = "TOP_SECRET_INBOUND_BODY_ALPHA_999";
    let sentinel_draft = "TOP_SECRET_APPROVAL_DRAFT_OMEGA_888";

    let uri = format_pairing_uri(
        "wss://192.168.1.99:7878/ws",
        &desktop_kp.public_bytes(),
        sentinel_code,
        None,
        Some("desk-zero-audit"),
        None,
    )
    .unwrap();

    let mut engine = MobileEngine::default();
    let hs = call_engine(
        &mut engine,
        "handshake_init",
        json!({ "uri": uri, "device_key_id": "ohos-mate70-01" }),
    );
    assert_eq!(hs["ok"], true);

    engine.state_mut().push_message(IncomingMessageInput {
        message_id: "m-audit-1".into(),
        conversation_id: "conv-audit".into(),
        conversation_title: Some("Audit Room".into()),
        channel_id: "feishu".into(),
        sender_id: "u-audit".into(),
        sender_name: "Auditor".into(),
        direction: MessageDirection::Inbound,
        body: sentinel_inbound.into(),
        timestamp_ms: 1_750_000_100_000,
        actor_id: Some("claude-code".into()),
        ai_takeover: Some(true),
        auto_surface: Some(true),
        conversation_avatar: None,
        owner_name: None,
        owner_avatar: None,
    });
    engine.state_mut().push_approval(IncomingApprovalInput {
        approval_id: "appr-audit".into(),
        conversation_id: "conv-audit".into(),
        conversation_title: Some("Audit Room".into()),
        channel_id: "feishu".into(),
        actor_id: "claude-code".into(),
        recipient_label: "Audit Room".into(),
        draft_body: sentinel_draft.into(),
        created_at_ms: 1_750_000_101_000,
    });

    // Persist ONLY non-secret metadata to disk.
    let metadata = engine.metadata().expect("metadata exists").clone();
    write_metadata_only_file(&meta_path, &metadata).expect("write non-secret metadata");

    // Round-trip read confirms non-secret fields are preserved.
    let loaded = read_metadata_only_file(&meta_path).expect("read non-secret metadata");
    assert_eq!(loaded, metadata);
    assert_eq!(loaded.device_key_id, "ohos-mate70-01");

    // Byte-scan every file in tempdir to guarantee ZERO message bodies, drafts, or pairing codes hit disk.
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        let bytes = std::fs::read(&path).unwrap();
        let content = String::from_utf8_lossy(&bytes);
        assert!(
            !content.contains(sentinel_inbound),
            "disk leak: inbound body found in {}",
            path.display()
        );
        assert!(
            !content.contains(sentinel_draft),
            "disk leak: approval draft found in {}",
            path.display()
        );
        assert!(
            !content.contains(sentinel_code),
            "disk leak: pairing code found in {}",
            path.display()
        );
    }

    // clear_memory wipes RAM messages, approvals, roster, and active session.
    let cleared = call_engine(
        &mut engine,
        "clear_memory",
        json!({ "keep_pairing_metadata": false }),
    );
    assert_eq!(cleared["ok"], true);
    assert!(!engine.has_active_session());
    assert!(engine.metadata().is_none());

    let snap = call_engine(&mut engine, "state_snapshot", json!({}));
    assert_eq!(snap["result"]["paired"], false);
    assert_eq!(snap["result"]["stats"]["roster_count"], 0);
    assert_eq!(snap["result"]["stats"]["live_message_count"], 0);
    assert_eq!(snap["result"]["stats"]["total_approval_count"], 0);
    assert_eq!(snap["result"]["stats"]["disk_body_bytes"], 0);
    assert_eq!(snap["result"]["stats"]["disk_avatar_bytes"], 0);
}

#[test]
fn real_avatars_and_group_owner_zero_disk_parity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let meta_path = dir.path().join("paired_meta.json");

    let avatar_png = encode_avatar_data_uri(
        "image/png",
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 42, 43, 44],
    )
    .expect("valid png data uri");
    let owner_svg = encode_avatar_data_uri(
        "image/svg+xml",
        br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="10" fill="#10b981"/></svg>"##,
    )
    .expect("valid svg data uri");

    let mut engine = MobileEngine::default();
    let desktop_kp = X25519Keypair::generate();
    let uri = format_pairing_uri(
        "tcp://127.0.0.1:8787",
        &desktop_kp.public_bytes(),
        "AVATAR-TEST-77",
        None,
        Some("desk-av"),
        None,
    )
    .unwrap();
    let hs = call_engine(&mut engine, "handshake_init", json!({ "uri": uri }));
    assert_eq!(hs["ok"], true);

    let sync_res = call_engine(
        &mut engine,
        "sync_apply",
        json!({
            "roster": [
                {
                    "conversation_id": "conv-feishu-grp",
                    "title": "Architecture Guild",
                    "channel_id": "feishu",
                    "channel_badge": "飞书",
                    "source": "ai_takeover",
                    "ai_takeover": true,
                    "active_actor_id": "claude-code",
                    "auto_surfaced": true,
                    "unread_count": 2,
                    "pending_approvals": 0,
                    "last_activity_ms": 1_750_000_500_000u64,
                    "last_preview": "Avatar parity check",
                    "avatar": avatar_png,
                    "owner_name": "Zhanping",
                    "owner_avatar": owner_svg
                }
            ],
            "contacts": [
                {
                    "contact_id": "u-alice",
                    "channel_id": "wechat",
                    "display_name": "Alice",
                    "avatar": avatar_png,
                    "owner_name": "OwnerA",
                    "owner_avatar": owner_svg
                },
                {
                    "contact_id": "u-untrusted",
                    "channel_id": "wecom",
                    "display_name": "Untrusted",
                    "avatar": "https://tracker.evil.example/pixel.png",
                    "owner_avatar": "file:///etc/passwd"
                }
            ]
        }),
    );
    assert_eq!(sync_res["ok"], true);
    assert_eq!(sync_res["result"]["applied_roster"], 1);
    assert_eq!(sync_res["result"]["applied_contacts"], 2);

    let snap = call_engine(&mut engine, "state_snapshot", json!({}));
    assert_eq!(snap["ok"], true);
    assert_eq!(snap["result"]["stats"]["disk_avatar_bytes"], 0);
    assert_eq!(snap["result"]["stats"]["contact_count"], 2);
    assert_eq!(snap["result"]["roster"][0]["avatar"], avatar_png);
    assert_eq!(snap["result"]["roster"][0]["owner_name"], "Zhanping");
    assert_eq!(snap["result"]["roster"][0]["owner_avatar"], owner_svg);

    let contacts = snap["result"]["contacts"].as_array().unwrap();
    let alice = contacts
        .iter()
        .find(|c| c["contact_id"] == "u-alice")
        .unwrap();
    assert_eq!(alice["avatar"], avatar_png);
    assert_eq!(alice["owner_avatar"], owner_svg);
    assert_eq!(alice["channel_badge"], "微信");

    let untrusted = contacts
        .iter()
        .find(|c| c["contact_id"] == "u-untrusted")
        .unwrap();
    assert!(untrusted.get("avatar").is_none());
    assert!(untrusted.get("owner_avatar").is_none());

    // Metadata persistence must never write avatar or owner_avatar payloads to disk.
    let meta = engine.metadata().unwrap().clone();
    write_metadata_only_file(&meta_path, &meta).unwrap();
    let on_disk = std::fs::read_to_string(&meta_path).unwrap();
    assert!(!on_disk.contains(&avatar_png));
    assert!(!on_disk.contains(&owner_svg));
    assert!(!on_disk.contains("data:image/"));

    // clear_memory wipes avatars & contacts completely.
    let cleared = call_engine(&mut engine, "clear_memory", json!({}));
    assert_eq!(cleared["ok"], true);
    assert_eq!(cleared["result"]["disk_avatar_bytes"], 0);
    let after = call_engine(&mut engine, "state_snapshot", json!({}));
    assert_eq!(after["result"]["roster"].as_array().unwrap().len(), 0);
    assert_eq!(after["result"]["contacts"].as_array().unwrap().len(), 0);
}

#[test]
fn bridge_e2ee_auto_reconnect_and_heartbeat_lifecycle() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn read_frame(stream: &mut std::net::TcpStream) -> Option<Vec<u8>> {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).ok()?;
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    fn write_frame(stream: &mut std::net::TcpStream, payload: &[u8]) {
        let len = (payload.len() as u32).to_be_bytes();
        stream.write_all(&len).unwrap();
        stream.write_all(payload).unwrap();
        stream.flush().unwrap();
    }

    let desktop_kp = X25519Keypair::generate();
    let desktop_pub = desktop_kp.public_bytes();
    let desktop_fp = compute_key_fingerprint(&desktop_pub);
    let code = "BRIDGE-RECON-9911";

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let endpoint = format!("tcp://127.0.0.1:{port}");

    let server = thread::spawn(move || {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().expect("accept");
            let hello_raw = read_frame(&mut sock).expect("client_hello");
            let hello: Value = serde_json::from_slice(&hello_raw).unwrap();
            let mob_pub =
                decode_public_key(hello["mobile_public_key_b64"].as_str().unwrap()).unwrap();
            let mut srv_sess =
                EncryptedSession::derive(&desktop_kp, mob_pub, code, SessionRole::Desktop).unwrap();
            let confirm_pt = serde_json::to_vec(&json!({
                "ok": true,
                "session_id": srv_sess.session_id(),
            }))
            .unwrap();
            let confirm_frame = srv_sess.encrypt(&confirm_pt, MOBILE_TRANSPORT_AAD).unwrap();
            let server_hello = serde_json::to_vec(&json!({
                "type": "server_hello",
                "version": 1,
                "ok": true,
                "session_id": srv_sess.session_id(),
                "desktop_key_fingerprint": desktop_fp,
                "confirm_frame": confirm_frame,
            }))
            .unwrap();
            write_frame(&mut sock, &server_hello);

            if idx == 0 {
                // Respond to initial heartbeat, then drop on next RPC to force auto-reconnect.
                let raw = read_frame(&mut sock).expect("hb req");
                let frame: EncryptedFrame = serde_json::from_slice(&raw).unwrap();
                let pt = srv_sess.decrypt(&frame, MOBILE_TRANSPORT_AAD).unwrap();
                let req: Value = serde_json::from_slice(&pt).unwrap();
                let resp_pt = serde_json::to_vec(&json!({
                    "id": req["id"],
                    "ok": true,
                    "result": { "running": true, "phase": "initial" }
                }))
                .unwrap();
                let resp_frame = srv_sess.encrypt(&resp_pt, MOBILE_TRANSPORT_AAD).unwrap();
                write_frame(&mut sock, &serde_json::to_vec(&resp_frame).unwrap());

                let _ = read_frame(&mut sock);
                drop(sock);
            } else {
                // Serve retried call after automatic X25519 re-handshake.
                let raw = read_frame(&mut sock).expect("retried req");
                let frame: EncryptedFrame = serde_json::from_slice(&raw).unwrap();
                let pt = srv_sess.decrypt(&frame, MOBILE_TRANSPORT_AAD).unwrap();
                let req: Value = serde_json::from_slice(&pt).unwrap();
                let resp_pt = serde_json::to_vec(&json!({
                    "id": req["id"],
                    "ok": true,
                    "result": { "ok": true, "phase": "resumed" }
                }))
                .unwrap();
                let resp_frame = srv_sess.encrypt(&resp_pt, MOBILE_TRANSPORT_AAD).unwrap();
                write_frame(&mut sock, &serde_json::to_vec(&resp_frame).unwrap());
            }
        }
    });

    let uri =
        format_pairing_uri(&endpoint, &desktop_pub, code, None, Some("desk-1"), None).unwrap();
    let mut engine = MobileEngine::default();

    let conn = call_engine(
        &mut engine,
        "transport_connect",
        json!({ "uri": uri, "now_ms": 10_000u64 }),
    );
    assert_eq!(conn["ok"], true);
    assert_eq!(conn["result"]["connection_state"]["state"], "connected");
    let sess1 = conn["result"]["session_id"].as_str().unwrap().to_string();

    let hb = call_engine(
        &mut engine,
        "transport_heartbeat",
        json!({ "now_ms": 15_000u64, "auto_reconnect": true }),
    );
    assert_eq!(hb["ok"], true);
    assert_eq!(hb["result"]["alive"], true);
    assert_eq!(hb["result"]["status"]["phase"], "initial");

    // Next call hits abrupt socket close -> transparent re-handshake with brand-new session_id.
    let resumed = call_engine(
        &mut engine,
        "transport_call",
        json!({ "method": "status", "params": {}, "now_ms": 20_000u64, "auto_reconnect": true }),
    );
    assert_eq!(resumed["ok"], true);
    assert_eq!(resumed["result"]["phase"], "resumed");

    let status = call_engine(&mut engine, "transport_status", json!({}));
    assert_eq!(status["ok"], true);
    assert_eq!(status["result"]["connection_state"]["state"], "connected");
    assert_eq!(status["result"]["connection_state"]["reconnect_count"], 1);
    let sess2 = status["result"]["session_id"].as_str().unwrap().to_string();
    assert_ne!(sess1, sess2);

    let snap = call_engine(&mut engine, "state_snapshot", json!({}));
    assert_eq!(snap["result"]["paired"], true);
    assert_eq!(snap["result"]["connection_state"]["state"], "connected");

    let disc = call_engine(&mut engine, "transport_disconnect", json!({}));
    assert_eq!(disc["ok"], true);
    assert_eq!(disc["result"]["connection_state"]["state"], "disconnected");

    server.join().expect("mock server joined");
}
