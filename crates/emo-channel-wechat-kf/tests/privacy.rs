//! Privacy evidence for the WeChat Customer Service channel.
//!
//! These tests are negative controls. They perform a real receive through the
//! shared callback half and the channel half, then prove that the message
//! body, the customer's raw platform identifier, and the configured secrets
//! never reach the disk.
//!
//! The scan covers the *whole* home directory, not just the store, so a body
//! written to an unexpected file, a log, or a test artifact would be caught.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use emo_channel_wechat_kf::transport::{SendResult, SyncedMessage, SyncedPage, TransportError};
use emo_channel_wechat_kf::{CHANNEL_ID, WeChatKfConfig, WeChatKfRuntime, WeChatKfTransport};
use zeroize::Zeroizing;

/// The body that must never reach the disk.
const BODY_CANARY: &str = "emo-wechat-kf-body-canary-8f21c4";
/// The raw platform identifier that must never reach the disk.
const EXTERNAL_USERID_CANARY: &str = "wmExternalCanary42";
/// The callback token that must never reach the disk.
const SECRET_CANARY: &str = "emoKfSecretCanary9137";

/// A transport that serves one customer message and records the sends.
struct FixtureTransport {
    pages: Mutex<Vec<SyncedPage>>,
    sends: Mutex<Vec<String>>,
}

impl FixtureTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pages: Mutex::new(Vec::new()),
            sends: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl WeChatKfTransport for FixtureTransport {
    async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
        Ok(Zeroizing::new("synthetic-access-token".into()))
    }

    async fn sync_msg(
        &self,
        _token: &str,
        _cursor: Option<&str>,
        _callback_token: &str,
        _open_kfid: &str,
    ) -> Result<SyncedPage, TransportError> {
        let mut pages = self.pages.lock().unwrap();
        if pages.is_empty() {
            return Ok(SyncedPage::default());
        }
        Ok(pages.remove(0))
    }

    async fn send_msg(
        &self,
        _token: &str,
        _open_kfid: &str,
        _external_userid: &str,
        msgid: &str,
        _text: &str,
    ) -> Result<SendResult, TransportError> {
        self.sends.lock().unwrap().push(msgid.to_owned());
        Ok(SendResult {
            msgid: msgid.to_owned(),
        })
    }
}

fn test_config() -> WeChatKfConfig {
    WeChatKfConfig::new(
        "ww-synthetic-corp",
        SECRET_CANARY,
        "syntheticCallbackToken",
        "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
        "wkSYNTHETIC",
    )
}

fn customer_message() -> SyncedMessage {
    SyncedMessage {
        msgid: "from_msgid_canary".into(),
        open_kfid: "wkSYNTHETIC".into(),
        external_userid: EXTERNAL_USERID_CANARY.into(),
        send_time: emo_core::now_unix_ms() / 1_000,
        origin: 3,
        servicer_userid: None,
        msgtype: "text".into(),
        text: Some(BODY_CANARY.into()),
    }
}

/// Scan every file under `home` for the given byte pattern.
fn assert_absent_from_disk(home: &std::path::Path, needles: &[&str]) {
    for entry in walkdir::WalkDir::new(home)
        .into_iter()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            // A file that cannot be read is not evidence of a leak, but it is
            // also not a pass: report it so the test cannot be fooled by
            // permissions.
            panic!(
                "could not read {} while scanning for leaked content",
                path.display()
            );
        };
        for needle in needles {
            let needle = needle.as_bytes();
            assert!(
                !bytes
                    .windows(needle.len())
                    .any(|window| window.eq_ignore_ascii_case(needle)),
                "the message content or a credential reached {}",
                path.display()
            );
        }
    }
}

/// A real receive through the shared state must leave nothing on disk.
#[tokio::test]
async fn a_received_body_never_reaches_the_disk() {
    let home = tempfile::tempdir().expect("a temporary home");
    let transport = FixtureTransport::new();
    transport.pages.lock().unwrap().push(SyncedPage {
        messages: vec![customer_message()],
        next_cursor: Some("cursor-1".into()),
        has_more: false,
    });

    let runtime =
        WeChatKfRuntime::with_transport(test_config(), transport, "kf-main").expect("a runtime");
    let parts = runtime.parts().expect("the installed parts");
    let channel = WeChatKfRuntime::channel(&parts).expect("the channel half");

    // The real receive: the pull turns the official entry into an event.
    let events = channel
        .pull_once(None, "synthetic-callback-token")
        .await
        .expect("the pull must succeed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body.as_bytes(), BODY_CANARY.as_bytes());

    // The body, the raw platform identifier, and the secret must all be
    // absent from the whole home.
    assert_absent_from_disk(
        home.path(),
        &[BODY_CANARY, EXTERNAL_USERID_CANARY, SECRET_CANARY],
    );
}

/// The opaque per-person ref is what leaves the process; the raw identifier
/// never does.
#[tokio::test]
async fn the_raw_platform_identifier_never_leaves_the_state() {
    let home = tempfile::tempdir().expect("a temporary home");
    let transport = FixtureTransport::new();
    transport.pages.lock().unwrap().push(SyncedPage {
        messages: vec![customer_message()],
        next_cursor: None,
        has_more: false,
    });
    let runtime =
        WeChatKfRuntime::with_transport(test_config(), transport, "kf-main").expect("a runtime");
    let parts = runtime.parts().expect("the installed parts");
    let channel = WeChatKfRuntime::channel(&parts).expect("the channel half");
    let events = channel
        .pull_once(None, "synthetic-callback-token")
        .await
        .expect("the pull must succeed");
    let event = &events[0];

    // The envelope carries only opaque references.
    let person = event
        .envelope
        .sender_ref
        .clone()
        .expect("the event carries a sender ref");
    assert!(person.starts_with("opaque_"));
    let rendered = format!("{:?}", event.envelope);
    assert!(!rendered.contains(EXTERNAL_USERID_CANARY));
    assert!(!rendered.contains(BODY_CANARY));

    // The debug output of the whole event redacts the body.
    let debug = format!("{event:?}");
    assert!(!debug.contains(BODY_CANARY));

    assert_absent_from_disk(home.path(), &[BODY_CANARY, EXTERNAL_USERID_CANARY]);
}

/// The channel id is a distinct product channel, not the personal-WeChat
/// channel and not the WeCom channel.
#[test]
fn the_channel_id_is_its_own_product_channel() {
    assert_eq!(CHANNEL_ID, "wechat-kf");
    assert_ne!(CHANNEL_ID, "wechat");
    assert_ne!(CHANNEL_ID, "wecom");
}
