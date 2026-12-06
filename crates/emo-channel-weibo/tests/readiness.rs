use std::fs;
use std::path::Path;

use emo_channel_weibo::{
    ENV_ACCESS_TOKEN, ENV_ACCOUNT_UID, ENV_APP_KEY, ENV_APP_SECRET, ReadinessReason, TokenInfo,
    WeiboConfig, readiness,
};

#[test]
fn public_readiness_api_is_fail_closed_with_synthetic_configuration() {
    let config = WeiboConfig::new("420042", "synthetic-secret", "synthetic-token", "910011")
        .expect("synthetic configuration has valid local shape");
    let state = readiness(Some(&config));

    assert!(state.configuration_present());
    assert!(!state.app_account_binding_verified());
    assert!(!state.send_text());
    assert!(!state.receive());
    assert!(!state.attachments());
    assert_eq!(
        state.send_reason(),
        ReadinessReason::OfficialSendContractUnavailable
    );
    assert_eq!(
        state.receive_reason(),
        ReadinessReason::InboundPathNotOwnerApproved
    );
    assert!(!format!("{state:?}").contains("synthetic-secret"));
}

#[test]
fn public_fixture_parser_checks_app_and_account_binding() {
    let fixture = include_str!("fixtures/token_info.json");
    let info: TokenInfo = serde_json::from_str(fixture).expect("synthetic fixture is valid JSON");
    let matching = WeiboConfig::new("420042", "synthetic-secret", "synthetic-token", "910011")
        .expect("synthetic configuration has valid local shape");
    let mismatched = WeiboConfig::new("420042", "synthetic-secret", "synthetic-token", "910012")
        .expect("synthetic configuration has valid local shape");

    assert!(matching.matches_token_info(&info));
    assert!(!mismatched.matches_token_info(&info));
    assert!(!format!("{matching:?}").contains("synthetic-secret"));
    assert!(!format!("{info:?}").contains("910011"));
}

#[test]
fn environment_contract_exposes_names_only() {
    assert_eq!(ENV_APP_KEY, "EMO_WEIBO_APP_KEY");
    assert_eq!(ENV_APP_SECRET, "EMO_WEIBO_APP_SECRET");
    assert_eq!(ENV_ACCESS_TOKEN, "EMO_WEIBO_ACCESS_TOKEN");
    assert_eq!(ENV_ACCOUNT_UID, "EMO_WEIBO_ACCOUNT_UID");
}

#[test]
fn readiness_crate_is_not_registered_as_a_live_channel() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let daemon_manifest = fs::read_to_string(root.join("crates/emo-daemon/Cargo.toml"))
        .expect("daemon manifest is readable");
    let onboarding_source = fs::read_to_string(root.join("crates/emo-onboarding/src/lib.rs"))
        .expect("onboarding registry is readable");
    let weibo_manifest = fs::read_to_string(root.join("crates/emo-channel-weibo/Cargo.toml"))
        .expect("Weibo manifest is readable");

    assert!(!daemon_manifest.contains("emo-channel-weibo"));
    assert!(!onboarding_source.contains("id: \"weibo\""));
    assert!(!weibo_manifest.contains("reqwest"));
    assert!(!weibo_manifest.contains("tokio"));
}
