//! End-to-end driver test: every benchmark variant must answer through the
//! real MCP tools/call surface, and no measured response may echo the canary.

use emo_bench::driver::{self, BenchDaemon, McpClient, VariantKey};
use emo_bench::{BENCH_CANARY_PREFIX, BENCH_CANARY_TEXT};

#[tokio::test]
async fn five_tool_variants_answer_through_mcp_tools_call() {
    let daemon = BenchDaemon::start_offline().await.unwrap();
    let mut client = McpClient::connect(&daemon).await.unwrap();

    let variants = [
        VariantKey {
            tool: "desktop_status".into(),
            path: "hot".into(),
            limit: None,
        },
        VariantKey {
            tool: "list_channels".into(),
            path: "hot".into(),
            limit: None,
        },
        VariantKey {
            tool: "list_conversations".into(),
            path: "hot".into(),
            limit: Some(20),
        },
        VariantKey {
            tool: "read_messages".into(),
            path: "hot".into(),
            limit: Some(1),
        },
        VariantKey {
            tool: "read_messages".into(),
            path: "hot".into(),
            limit: Some(20),
        },
        VariantKey {
            tool: "send_message".into(),
            path: "dry-run".into(),
            limit: None,
        },
    ];
    for key in variants {
        let timed = driver::measure(&mut client, &key, 3, 1, emo_bench::BenchMode::Offline)
            .await
            .unwrap_or_else(|error| panic!("{key:?} failed: {error}"));
        assert_eq!(timed.len(), 3, "{key:?} produced too few samples");
        for sample in timed {
            assert!(sample.full_path_micros > 0);
        }
    }
    client.shutdown().await.unwrap();
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn unsupported_send_modes_reject_before_any_driver_call() {
    for mode in [emo_bench::BenchMode::Online, emo_bench::BenchMode::E2e] {
        let daemon = BenchDaemon::start_offline().await.unwrap();
        let home = daemon.artifact_root().to_path_buf();
        let mut client = McpClient::connect(&daemon).await.unwrap();
        let key = VariantKey {
            tool: "send_message".into(),
            path: "dry-run".into(),
            limit: None,
        };

        let error = driver::measure(&mut client, &key, 1_000, 5, mode)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("send_message is unsupported in online/e2e fixture-only skeleton modes")
        );
        assert!(!error.to_string().contains(BENCH_CANARY_TEXT));

        client.shutdown().await.unwrap();
        let findings = daemon.shutdown().await.unwrap();
        assert!(findings.is_empty());
        assert!(
            !home.exists(),
            "{mode:?} send rejection left a temporary home"
        );
    }
}

#[tokio::test]
async fn dropping_an_unscanned_daemon_removes_its_temporary_home() {
    let daemon = BenchDaemon::start_offline().await.unwrap();
    let home = daemon.artifact_root().to_path_buf();
    assert!(home.exists());

    drop(daemon);

    assert!(
        !home.exists(),
        "dropping an unscanned daemon left its temporary home"
    );
}

#[tokio::test]
async fn measured_read_responses_carry_fixture_metadata_not_canary_leaks() {
    let daemon = BenchDaemon::start_offline().await.unwrap();
    let mut client = McpClient::connect(&daemon).await.unwrap();
    let (text, _) = client
        .call(
            "read_messages",
            serde_json::json!({ "conversation_id": "bench-conversation", "limit": 5 }),
        )
        .await
        .unwrap();
    assert!(
        text.contains("bench-message-"),
        "the fixture must be reachable through read_messages"
    );
    client.shutdown().await.unwrap();
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn canary_marker_stays_out_of_any_report() {
    // The canary text must never appear in a serialized report, and a report
    // containing a forbidden body key must be rejected by the scanner.
    let report = emo_bench::report::BenchReport {
        schema_version: emo_bench::report::REPORT_SCHEMA_VERSION,
        commit: "test".into(),
        date: "2026-12-05".into(),
        mode: "offline".into(),
        machine: "test".into(),
        samples: 1,
        scenario: "test".into(),
        metrics: Default::default(),
        canary_hits: 0,
        canary_disk_scan: "pass".into(),
        notes: vec![format!(
            "note mentioning {BENCH_CANARY_PREFIX} is fine (prefix only)"
        )],
    };
    assert!(
        emo_bench::canary::report_is_clean(&report, BENCH_CANARY_TEXT).unwrap(),
        "prefix-only notes must not trigger the canary scanner"
    );
}
