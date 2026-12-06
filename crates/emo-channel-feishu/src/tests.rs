use std::sync::Mutex;

use async_trait::async_trait;
use emo_core::{AttachmentRef, ChannelSender, EventSource, MessageKind, SecretBytes};
use serde_json::Value;

use super::channel::{FeishuChannel, parse_event};
use super::config::FeishuConfig;
use super::transport::FeishuTransport;

const TEXT_FIXTURE: &str = include_str!("../tests/fixtures/message_text.json");
const FILE_FIXTURE: &str = include_str!("../tests/fixtures/message_file.json");

#[derive(Default)]
struct MockTransport {
    sent_text: Mutex<Vec<(String, String)>>,
    sent_files: Mutex<Vec<(String, String, usize)>>,
    downloads: Mutex<Vec<(String, String, String)>>,
}

#[async_trait]
impl FeishuTransport for MockTransport {
    async fn send_text(&self, chat_id: &str, text: &str) -> emo_core::EmoResult<String> {
        self.sent_text
            .lock()
            .unwrap()
            .push((chat_id.to_owned(), text.to_owned()));
        Ok("om_sent_text".into())
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> emo_core::EmoResult<String> {
        self.sent_files.lock().unwrap().push((
            chat_id.to_owned(),
            file_name.to_owned(),
            bytes.len(),
        ));
        Ok("om_sent_file".into())
    }

    async fn download_resource(
        &self,
        message_id: &str,
        file_key: &str,
        resource_type: &str,
    ) -> emo_core::EmoResult<Vec<u8>> {
        self.downloads.lock().unwrap().push((
            message_id.to_owned(),
            file_key.to_owned(),
            resource_type.to_owned(),
        ));
        Ok(b"recorded file body".to_vec())
    }

    async fn bot_open_id(&self) -> emo_core::EmoResult<Option<String>> {
        Ok(Some("ou_bot".into()))
    }
}

fn config() -> FeishuConfig {
    FeishuConfig::new("cli_test", "secret", feishu_ws::FEISHU_DOMAIN).with_bot_open_id("ou_bot")
}

fn fixture(value: &str) -> Value {
    serde_json::from_str(value).unwrap()
}

#[test]
fn parses_recorded_direct_text_without_logging_body() {
    let message = parse_event(&fixture(TEXT_FIXTURE), Some("ou_bot")).unwrap();
    assert_eq!(message.envelope.source, "feishu");
    assert_eq!(message.envelope.conversation_id, "oc_direct");
    assert_eq!(message.envelope.message_id, "om_recorded_1");
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert_eq!(message.body.as_bytes(), b"hello from Feishu");
    assert_eq!(message.envelope.size, message.body.len());
    assert_eq!(message.envelope.timestamp, 1_720_000_000_123);
    assert!(!format!("{:?}", message.body).contains("hello from Feishu"));
}

#[test]
fn accepts_group_file_only_when_bot_is_mentioned() {
    let payload = fixture(FILE_FIXTURE);
    let message = parse_event(&payload, Some("ou_bot")).unwrap();
    assert_eq!(message.envelope.kind, MessageKind::File);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].file_key, "file_v3_abc");
    assert_eq!(
        message.attachments[0].file_name.as_deref(),
        Some("report.pdf")
    );
    assert_eq!(message.envelope.mentions, vec!["ou_bot"]);

    assert!(parse_event(&payload, Some("ou_someone_else")).is_none());
    assert!(
        parse_event(&payload, None).is_none(),
        "group events fail closed when the bot identity is unknown"
    );
    let mut without_mentions = payload;
    without_mentions["event"]["message"]["mentions"] = serde_json::json!([]);
    assert!(parse_event(&without_mentions, Some("ou_bot")).is_none());
}

#[test]
fn long_provider_attachment_metadata_does_not_drop_the_message() {
    let mut payload = fixture(FILE_FIXTURE);
    let file_name = "季度报告".repeat(40);
    assert!(file_name.len() > 255);
    let content = serde_json::json!({
        "file_key": "file_v3_long_name",
        "file_name": file_name,
    })
    .to_string();
    payload["event"]["message"]["content"] = serde_json::json!(content);

    let message = parse_event(&payload, Some("ou_bot")).unwrap();
    assert_eq!(message.envelope.kind, MessageKind::File);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].file_key, "file_v3_long_name");
    assert_eq!(
        message.attachments[0].file_name.as_deref(),
        Some(file_name.as_str())
    );
}

#[test]
fn empty_provider_file_key_does_not_drop_the_message() {
    let mut payload = fixture(FILE_FIXTURE);
    let content = serde_json::json!({
        "file_key": "",
        "file_name": "report.pdf",
    })
    .to_string();
    payload["event"]["message"]["content"] = serde_json::json!(content);

    // There is no usable attachment reference, but the conversation turn and
    // mention still belong to the daemon and must not be lost.
    let message = parse_event(&payload, Some("ou_bot")).unwrap();
    assert_eq!(message.envelope.kind, MessageKind::File);
    assert_eq!(message.envelope.mentions, vec!["ou_bot"]);
    assert!(message.attachments.is_empty());
}

#[test]
fn rejects_non_message_and_bot_sender_events() {
    let mut payload = fixture(TEXT_FIXTURE);
    payload["header"]["event_type"] = serde_json::json!("im.chat.updated_v1");
    assert!(parse_event(&payload, None).is_none());

    let mut payload = fixture(TEXT_FIXTURE);
    payload["event"]["sender"]["sender_type"] = serde_json::json!("app");
    assert!(parse_event(&payload, None).is_none());
}

#[tokio::test]
async fn channel_deduplicates_retried_events() {
    let transport = std::sync::Arc::new(MockTransport::default());
    let channel = FeishuChannel::new(config(), transport).unwrap();
    assert!(channel.enqueue_event(fixture(TEXT_FIXTURE)));
    assert!(channel.enqueue_event(fixture(TEXT_FIXTURE)));
    let first = channel.next_event().await.unwrap();
    assert_eq!(first.envelope.message_id, "om_recorded_1");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), channel.next_event())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sends_text_file_and_downloads_attachment() {
    let transport = std::sync::Arc::new(MockTransport::default());
    let channel = FeishuChannel::new(config(), transport.clone()).unwrap();
    let sent = channel
        .send_text("oc_direct", &SecretBytes::from_text("reply"), None)
        .await
        .unwrap();
    assert_eq!(sent.message_id, "om_sent_text");
    assert_eq!(
        transport.sent_text.lock().unwrap().as_slice(),
        &[("oc_direct".to_owned(), "reply".to_owned())]
    );

    let sent_file = channel
        .send_file(
            "oc_group",
            "../../unsafe\nname.txt",
            &SecretBytes::new(vec![1_u8, 2, 3]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(sent_file.size, 3);
    {
        let files = transport.sent_files.lock().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].1, "unsafe_name.txt");
    }

    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("download.bin");
    let attachment = AttachmentRef {
        file_key: "file_v3_abc".into(),
        file_name: Some("report.pdf".into()),
        message_id: "om_recorded_2".into(),
        file_type: Some("file".into()),
    };
    let written = channel
        .download_file(&attachment, &destination)
        .await
        .unwrap();
    assert_eq!(written, 18);
    assert_eq!(
        tokio::fs::read(&destination).await.unwrap(),
        b"recorded file body"
    );
    assert_eq!(
        transport.downloads.lock().unwrap().as_slice(),
        &[("om_recorded_2".into(), "file_v3_abc".into(), "file".into())]
    );
    assert!(
        channel
            .download_file(&attachment, &destination)
            .await
            .is_err()
    );
}
