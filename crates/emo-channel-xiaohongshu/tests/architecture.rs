//! Static invariants for the Xiaohongshu challenge adapter and its separate,
//! memory-only customer-service contracts.
//!
//! These checks fail the build if the registered adapter grows beyond the
//! documented GET challenge or if the contracts relax a privacy boundary.

#[test]
fn adapter_implements_only_the_official_get_challenge() {
    let lib = include_str!("../src/lib.rs");
    let challenge = include_str!("../src/challenge.rs");

    assert!(lib.contains("vec![WebhookCapability::Challenge]"));
    assert!(!lib.contains("WebhookCapability::InboundEvent"));
    assert!(!lib.contains("WebhookCapability::SendInSession"));
    assert!(!lib.contains("WebhookCapability::AttachmentReceive"));
    assert!(!lib.contains("WebhookCapability::AttachmentSend"));
    assert!(!lib.contains("WebhookCapability::Recall"));
    assert!(!lib.contains("WebhookCapability::LeadNotification"));

    // A non-GET request is rejected before any body handling or ACK.
    assert!(lib.contains("if request.method != \"GET\""));
    assert!(lib.contains("WebhookReject::BadPayload"));

    // The official formula: sort, concatenate without a separator, SHA-1.
    assert!(challenge.contains("values.sort_unstable()"));
    assert!(challenge.contains("hasher.update(value.as_bytes())"));
    assert!(!challenge.contains("let mut signed = String::new()"));
    assert!(challenge.contains("ct_eq(&self.signature)"));
    assert!(challenge.contains("AckResponse::text(200, self.echostr.clone())"));
}

#[test]
fn adapter_has_no_outbound_client_public_listener_or_message_storage() {
    let lib = include_str!("../src/lib.rs");
    let challenge = include_str!("../src/challenge.rs");
    let manifest = include_str!("../Cargo.toml");
    // Only the runtime dependency section matters; `tokio` is a dev-dependency
    // used by the Unix-socket integration test.
    let runtime_dependencies = manifest
        .split("[dev-dependencies]")
        .next()
        .unwrap_or_default();

    for source in [lib, challenge] {
        for forbidden in [
            "TcpListener",
            "TcpStream",
            "reqwest",
            "std::fs",
            "std::process",
            "Command::new",
            "pub body:",
            "pub text:",
            "pub content:",
            "pub payload:",
            "pub ciphertext:",
            "println!",
            "eprintln!",
            "log::",
            "tracing::",
        ] {
            assert!(
                !source.contains(forbidden),
                "forbidden Xiaohongshu surface: {forbidden}"
            );
        }
    }

    // The adapter depends on the shared foundation, not on a network client.
    assert!(!runtime_dependencies.contains("reqwest"));
    assert!(!runtime_dependencies.contains("tokio"));
    assert!(manifest.contains("emo-webhook"));
    assert!(manifest.contains("sha1"));
}

#[test]
fn credentials_stay_environment_only_and_never_reach_diagnostics() {
    let lib = include_str!("../src/lib.rs");
    let subsystem = include_str!("../../../docs/subsystems/emo-channel-xiaohongshu.md");
    let channels = include_str!("../../../docs/channels/xiaohongshu.md");
    let normalized = subsystem.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(lib.contains("pub const TOKEN_ENV: &str = \"XIAOHONGSHU_WEBHOOK_TOKEN\""));
    assert!(lib.contains("std::env::var(env_name)"));
    assert!(lib.contains("Zeroizing::new(token)"));
    assert!(!lib.contains("println!"));

    assert!(subsystem.contains("signing_secret_env"));
    assert!(subsystem.contains("EMO_WEBHOOK_GATEWAY_TOKEN"));
    assert!(subsystem.contains("not documented platform limits"));
    assert!(normalized.contains("does not invent a five-minute expiry check"));
    assert!(channels.contains("不猜测“五分钟过期”等未文档化条件"));

    // Official token-refresh caveats must remain visible in both documentation
    // surfaces. The five-minute old-token transition is distinct from the
    // undocumented webhook timestamp expiry rule asserted above.
    assert!(normalized.contains("five-minute old-token transition"));
    assert!(normalized.contains("at most two newest tokens"));
    assert!(normalized.contains("`data` is optional"));
    assert!(channels.contains("旧 token 有 5 分钟过渡期"));
    assert!(channels.contains("最多两个最新 token"));
    assert!(channels.contains("`data` 为可选字段"));
}

#[test]
fn customer_service_contracts_are_memory_only_and_not_platform_transport() {
    let contract = include_str!("../src/customer_service.rs");
    let lib = include_str!("../src/lib.rs");
    let manifest = include_str!("../Cargo.toml");
    let runtime_dependencies = manifest
        .split("[dev-dependencies]")
        .next()
        .unwrap_or_default();

    // Production registration remains challenge-only even though a separate
    // crate-local module contains a documented send-plan contract.
    assert!(lib.contains("vec![WebhookCapability::Challenge]"));
    assert!(!lib.contains("customer_service::"));

    // Callback parsing is expressly out of scope until the owner authorizes a
    // separately specified implementation.
    assert!(!contract.contains("parse_documented_plaintext"));
    assert!(!contract.contains("InboundMessage"));
    assert!(!contract.contains("Envelope"));
    assert!(!contract.contains("emo_webhook::opaque_ref"));
    assert!(!contract.contains("deny_unknown_fields"));

    // Approval is exact-bound and consumed before a plan can be constructed.
    assert!(contract.contains("pub struct ReplyAuthorization"));
    assert!(contract.contains("content_sha256: Zeroizing<[u8; 32]>"));
    assert!(contract.contains("app_id: Zeroizing<String>"));
    assert!(contract.contains("connection_id: Zeroizing<String>"));
    assert!(contract.contains("recipient_openid: Zeroizing<String>"));
    assert!(contract.contains("operation: &'static str"));
    assert!(contract.contains("approval: Option<ReplyApproval>"));
    assert!(contract.contains(".take()"));
    assert!(contract.contains("authorization: &mut ReplyAuthorization"));
    assert!(contract.contains("pub struct ReplyPolicy"));
    assert!(contract.contains("generation: AtomicU64"));
    assert!(contract.contains("grant: ReplyGrant"));
    assert!(contract.contains("approval.grant.revalidate()?"));
    assert!(contract.contains("inner.grant.revalidate()?"));
    assert!(contract.contains("fn validate_text_content(content: &SecretBytes)"));
    assert!(contract.contains("content.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES"));
    assert!(contract.contains("Sha256::digest(text.as_bytes())"));
    assert!(contract.contains(".ct_eq("));
    assert!(contract.contains("approval.operation != TEXT_REPLY_OPERATION"));
    assert!(contract.contains("fn authorization_rejects_changed_content()"));
    assert!(contract.contains("fn authorization_rejects_changed_recipient()"));
    assert!(contract.contains("fn authorization_rejects_changed_app()"));
    assert!(contract.contains("fn authorization_rejects_changed_connection()"));
    assert!(contract.contains("fn authorization_is_single_use_and_rejects_replay()"));
    assert!(contract.contains("fn authorization_rejects_invalid_content_before_planning()"));
    assert!(contract.contains("fn builder_revalidates_policy_generation_before_planning()"));
    assert!(contract.contains(
        "fn plan_consumption_rejects_revoked_disabled_or_changed_policy_without_sending()"
    ));
    assert!(
        contract.contains("fn plan_consumption_rejects_invalid_content_before_sampling_clock()")
    );
    assert!(contract.contains("fn plan_consumption_enforces_exact_expiry_boundaries()"));
    assert!(contract.contains("app_id != approval.app_id.as_str()"));
    assert!(contract.contains("connection_id != approval.connection_id.as_str()"));
    assert!(contract.contains("openid != approval.recipient_openid.as_str()"));
    assert!(contract.contains("(0..REPLY_WINDOW_SECS).contains(&elapsed)"));
    assert!(contract.contains("explicitly_approved: bool"));
    assert!(contract.contains("SecretBytes::new(encoded)"));
    assert!(contract.contains("local policy approximation only"));
    assert!(contract.contains("Production sending remains"));

    for forbidden in [
        "TcpListener",
        "TcpStream",
        "reqwest",
        "std::fs",
        "std::process",
        "Command::new",
        "std::env::var",
        "println!",
        "eprintln!",
        "log::",
        "tracing::",
    ] {
        assert!(
            !contract.contains(forbidden),
            "forbidden contract surface: {forbidden}"
        );
    }
    assert!(!runtime_dependencies.contains("reqwest"));
    assert!(!runtime_dependencies.contains("tokio"));
    assert!(!contract.contains("pub body: String"));
    assert!(!contract.contains("pub text: String"));
    assert!(!contract.contains("pub content: String"));
    assert!(!contract.contains("access_token:"));
}

#[test]
fn customer_service_plan_is_opaque_single_use_and_revalidates_every_binding() {
    let contract = include_str!("../src/customer_service.rs");

    assert!(
        contract.contains("pub struct TextReplyPlan {\n    inner: Option<TextReplyPlanInner>,\n}")
    );
    assert!(contract.contains("struct TextReplyPlanInner {"));
    assert!(!contract.contains("impl Clone for TextReplyPlan"));
    for forbidden in [
        "pub endpoint:",
        "pub body:",
        "pub app_id:",
        "pub connection_id:",
        "pub recipient_openid:",
        "pub operation:",
        "pub content_sha256:",
        "pub grant:",
        "pub reply_window_started_at_unix_secs:",
        "pub expires_at_unix_secs:",
        "pub created_at_monotonic:",
        "pub expires_at_monotonic:",
    ] {
        assert!(
            !contract.contains(forbidden),
            "plan capability must not expose {forbidden}"
        );
    }

    assert!(
        contract
            .contains("pub struct TrustedClock {\n    unix_secs: i64,\n    monotonic: Instant,\n}")
    );
    assert!(contract.contains("#[cfg(test)]\n    fn synthetic("));
    assert!(contract.contains("```compile_fail"));
    assert!(contract.contains("pub struct TextReplyBody<'a>"));
    assert!(!contract.contains("impl Clone for TextReplyBody"));
    assert!(contract.contains(".field(\"endpoint\", &self.endpoint())"));

    let plan_impl = contract
        .split("impl TextReplyPlan {")
        .nth(1)
        .expect("opaque plan implementation")
        .split("/// Build the documented business JSON")
        .next()
        .expect("plan implementation boundary");
    assert!(!plan_impl.contains("pub fn body"));

    let constructor = contract
        .split("pub fn new_for_text_reply(")
        .nth(1)
        .expect("fallible authorization constructor")
        .split("fn consume(&mut self)")
        .next()
        .expect("authorization constructor boundary");
    let constructor_validate = constructor
        .find("validate_text_content(content)?")
        .expect("validate content before authorization hashing");
    let constructor_digest = constructor
        .find("Sha256::digest(content.as_bytes())")
        .expect("authorization digest");
    assert!(constructor_validate < constructor_digest);

    let builder = contract
        .split("pub fn build_text_reply_plan(")
        .nth(1)
        .expect("reply plan builder")
        .split("fn validate_text_content")
        .next()
        .expect("builder boundary");
    let builder_validate = builder
        .find("validate_text_content(text)?")
        .expect("validate content before builder hashing");
    let builder_digest = builder
        .find("Sha256::digest(text.as_bytes())")
        .expect("builder digest");
    assert!(builder_validate < builder_digest);

    let consume = contract
        .split("pub fn consume<T>(")
        .nth(1)
        .expect("single-use consumption API");
    assert!(consume.contains("self.consume_with_clock(context, content, TrustedClock::now, send)"));
    let validation = consume
        .split("Ok(send(")
        .next()
        .expect("validation before sender invocation");
    let take = validation
        .find(".take()")
        .expect("consume plan before validation");
    let validate_content = validation
        .find("validate_text_content(content)?")
        .expect("validate content before consumption hashing");
    let validate_context = validation
        .find("valid_identifier")
        .expect("validate context");
    let digest = validation
        .find("Sha256::digest(content.as_bytes())")
        .expect("content digest");
    let revalidate_policy = validation
        .find("inner.grant.revalidate()?")
        .expect("revalidate revocable policy grant");
    let sample_clock = validation
        .find("let now = now();")
        .expect("sample trusted clock after content and policy work");
    let deadline = validation
        .find("now.unix_secs < inner.reply_window_started_at_unix_secs")
        .expect("final deadline check");
    assert!(take < validate_content);
    assert!(validate_content < validate_context);
    assert!(validate_context < digest);
    assert!(digest < revalidate_policy);
    assert!(revalidate_policy < sample_clock);
    assert!(sample_clock < deadline);
    assert!(validation.contains("ok_or(ContractError::PlanConsumed)"));
    for binding in [
        "context.app_id != inner.app_id.as_str()",
        "context.connection_id != inner.connection_id.as_str()",
        "context.recipient_openid != inner.recipient_openid.as_str()",
        "context.operation != inner.operation",
        "context.endpoint != inner.endpoint",
        "Sha256::digest(content.as_bytes())",
        ".ct_eq(",
        "inner.grant.revalidate()?",
        "now.unix_secs < inner.reply_window_started_at_unix_secs",
        "now.unix_secs >= inner.expires_at_unix_secs",
        "now.monotonic < inner.created_at_monotonic",
        "now.monotonic >= inner.expires_at_monotonic",
    ] {
        assert!(
            validation.contains(binding),
            "consumption must revalidate {binding}"
        );
    }

    for regression in [
        "fn plan_consumption_is_single_use_and_invokes_sender_once()",
        "fn plan_consumption_rejects_wrong_context_without_sending()",
        "fn plan_consumption_rejects_changed_content_without_sending()",
        "fn plan_consumption_rejects_invalid_content_before_sampling_clock()",
        "fn plan_consumption_enforces_exact_expiry_boundaries()",
        "fn plan_consumption_rejects_expired_or_rolled_back_clock_without_sending()",
        "fn diagnostics_do_not_expose_content_identifiers_or_approval_state()",
    ] {
        assert!(
            contract.contains(regression),
            "missing regression: {regression}"
        );
    }
}
