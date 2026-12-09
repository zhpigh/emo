use std::sync::Arc;

use emo_channel_whatsapp::WhatsAppWebhookAdapter;
use emo_core::SecretBytes;
use emo_webhook::{
    ConnectionProfile, EventAcceptance, WebhookListenerConfig, WebhookRegistry, WebhookServer,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn profile() -> ConnectionProfile {
    let mut profile =
        ConnectionProfile::new("wa-main", "whatsapp", "business_account", "cloud_api");
    profile.enabled = true;
    profile.ingress.configured = true;
    profile.capabilities.verified = true;
    profile.capabilities.inbound_event = true;
    profile.signing_secret_env = Some("EMO_TEST_WHATSAPP_IPC_APP_SECRET".into());
    profile.platform_identity = Some("123456789".into());
    profile
}

fn body() -> Vec<u8> {
    let timestamp = (emo_core::now_unix_ms() / 1_000).to_string();
    let text = "x".repeat(16);
    format!(
        "{{\"object\":\"whatsapp_business_account\",\"entry\":[{{\"id\":\"waba\",\"changes\":[{{\"value\":{{\"messaging_product\":\"whatsapp\",\"metadata\":{{\"display_phone_number\":\"15550000000\",\"phone_number_id\":\"123456789\"}},\"messages\":[{{\"from\":\"8613812345678\",\"id\":\"wamid.IPC_SYNTHETIC\",\"timestamp\":\"{timestamp}\",\"type\":\"text\",\"text\":{{\"body\":\"{text}\"}}}}]}},\"field\":\"messages\"}}]}}]}}"
    )
    .into_bytes()
}

fn signature(body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(b"ipc-app-secret").unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn batch_body() -> Vec<u8> {
    let mut payload: serde_json::Value = serde_json::from_slice(&body()).unwrap();
    let messages = payload["entry"][0]["changes"][0]["value"]["messages"]
        .as_array_mut()
        .unwrap();
    let mut second = messages[0].clone();
    second["id"] = serde_json::Value::String("wamid.IPC_SYNTHETIC_2".into());
    messages.push(second);
    serde_json::to_vec(&payload).unwrap()
}

async fn request(
    path: &std::path::Path,
    body: &[u8],
    gateway_token: &str,
    signed: bool,
) -> Vec<u8> {
    let mut stream = UnixStream::connect(path).await.unwrap();
    let signature = if signed {
        signature(body)
    } else {
        "sha256=00".to_owned()
    };
    let request = format!(
        "POST /v1/webhooks/whatsapp/wa-main HTTP/1.1\r\nHost: local\r\nContent-Length: {}\r\nX-Emo-Gateway-Token: {}\r\nX-Hub-Signature-256: {}\r\n\r\n",
        body.len(),
        gateway_token,
        signature,
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    response
}

fn status(response: &[u8]) -> u16 {
    let first_line = std::str::from_utf8(response)
        .unwrap()
        .split("\r\n")
        .next()
        .unwrap();
    first_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn signed_meta_event_crosses_private_socket_once_and_never_persists_body() {
    let _lock = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET", "ipc-app-secret");
    }
    let directory = tempdir().unwrap();
    let socket = directory.path().join("webhook.sock");
    let mut registry = WebhookRegistry::from_profiles(vec![profile()]).unwrap();
    registry
        .register_adapter("wa-main", WhatsAppWebhookAdapter::new())
        .unwrap();
    let listener = WebhookListenerConfig {
        gateway_token: SecretBytes::from_text("gateway-token"),
        ..WebhookListenerConfig::default()
    };
    let mut server = WebhookServer::start(listener, registry, &socket)
        .await
        .unwrap();
    let mut inbound = server.take_inbound();
    let body = body();
    let first_request = tokio::spawn({
        let body = body.clone();
        let socket = socket.clone();
        async move { request(&socket, &body, "gateway-token", true).await }
    });
    let pending = inbound.recv().await.unwrap();
    let (event, acceptance) = pending.into_parts();
    assert_eq!(event.body.len(), 16);
    assert!(!format!("{event:?}").contains(&"x".repeat(16)));
    assert!(acceptance.try_start());
    acceptance.finish(EventAcceptance::Accepted);
    assert_eq!(status(&first_request.await.unwrap()), 200);

    let duplicate_request = tokio::spawn({
        let body = body.clone();
        let socket = socket.clone();
        async move { request(&socket, &body, "gateway-token", true).await }
    });
    assert_eq!(status(&duplicate_request.await.unwrap()), 200);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), inbound.recv())
            .await
            .is_err()
    );

    let forged = request(&socket, &body, "gateway-token", false).await;
    assert_eq!(status(&forged), 401);
    server.shutdown().await.unwrap();
    unsafe {
        std::env::remove_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET");
    }
}

#[tokio::test]
async fn signed_batch_is_queued_only_after_each_event_is_accepted() {
    let _lock = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET", "ipc-app-secret");
    }
    let directory = tempdir().unwrap();
    let socket = directory.path().join("webhook.sock");
    let mut registry = WebhookRegistry::from_profiles(vec![profile()]).unwrap();
    registry
        .register_adapter("wa-main", WhatsAppWebhookAdapter::new())
        .unwrap();
    let listener = WebhookListenerConfig {
        gateway_token: SecretBytes::from_text("gateway-token"),
        ..WebhookListenerConfig::default()
    };
    let mut server = WebhookServer::start(listener, registry, &socket)
        .await
        .unwrap();
    let mut inbound = server.take_inbound();
    let batch = batch_body();
    let request_task = tokio::spawn({
        let batch = batch.clone();
        let socket = socket.clone();
        async move { request(&socket, &batch, "gateway-token", true).await }
    });
    for _ in 0..2 {
        let pending = inbound.recv().await.unwrap();
        let (event, acceptance) = pending.into_parts();
        assert_eq!(event.body.len(), 16);
        assert!(acceptance.try_start());
        acceptance.finish(EventAcceptance::Accepted);
    }
    assert_eq!(status(&request_task.await.unwrap()), 200);
    server.shutdown().await.unwrap();
    unsafe {
        std::env::remove_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET");
    }
}

#[tokio::test]
async fn wrong_gateway_token_is_rejected_before_platform_verification() {
    let _lock = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET", "ipc-app-secret");
    }
    let directory = tempdir().unwrap();
    let socket = directory.path().join("webhook.sock");
    let mut registry = WebhookRegistry::from_profiles(vec![profile()]).unwrap();
    registry
        .register_adapter("wa-main", Arc::new(WhatsAppWebhookAdapter))
        .unwrap();
    let listener = WebhookListenerConfig {
        gateway_token: SecretBytes::from_text("gateway-token"),
        ..WebhookListenerConfig::default()
    };
    let mut server = WebhookServer::start(listener, registry, &socket)
        .await
        .unwrap();
    let mut inbound = server.take_inbound();
    let response = request(&socket, &body(), "wrong-token", true).await;
    assert_eq!(status(&response), 401);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), inbound.recv())
            .await
            .is_err()
    );
    server.shutdown().await.unwrap();
    unsafe {
        std::env::remove_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET");
    }
}

fn synthetic_status() -> serde_json::Value {
    serde_json::json!([{
        "id": "wamid.IPC_OUTBOUND",
        "status": "delivered",
        "timestamp": "1",
        "recipient_id": "8613812345678"
    }])
}

fn statuses_only_body() -> Vec<u8> {
    let mut payload: serde_json::Value = serde_json::from_slice(&body()).unwrap();
    let value = payload["entry"][0]["changes"][0]["value"]
        .as_object_mut()
        .unwrap();
    value.remove("messages");
    value.insert("statuses".into(), synthetic_status());
    serde_json::to_vec(&payload).unwrap()
}

fn mixed_body() -> Vec<u8> {
    let mut payload: serde_json::Value = serde_json::from_slice(&body()).unwrap();
    let value = &mut payload["entry"][0]["changes"][0]["value"];
    let mut image = value["messages"][0].clone();
    image["id"] = serde_json::Value::String("wamid.IPC_IMAGE".into());
    image["type"] = serde_json::Value::String("image".into());
    image.as_object_mut().unwrap().remove("text");
    image["image"] = serde_json::json!({"id": "media-synthetic"});
    value["messages"].as_array_mut().unwrap().push(image);
    value["statuses"] = synthetic_status();
    serde_json::to_vec(&payload).unwrap()
}

async fn start_server(socket: &std::path::Path) -> WebhookServer {
    let mut registry = WebhookRegistry::from_profiles(vec![profile()]).unwrap();
    registry
        .register_adapter("wa-main", WhatsAppWebhookAdapter::new())
        .unwrap();
    let listener = WebhookListenerConfig {
        gateway_token: SecretBytes::from_text("gateway-token"),
        ..WebhookListenerConfig::default()
    };
    WebhookServer::start(listener, registry, socket)
        .await
        .unwrap()
}

#[tokio::test]
async fn signed_statuses_only_batch_is_acked_without_enqueue() {
    let _lock = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET", "ipc-app-secret");
    }
    let directory = tempdir().unwrap();
    let socket = directory.path().join("webhook.sock");
    let mut server = start_server(&socket).await;
    let mut inbound = server.take_inbound();
    let response = request(&socket, &statuses_only_body(), "gateway-token", true).await;
    assert_eq!(status(&response), 200);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), inbound.recv())
            .await
            .is_err()
    );
    // Forged signatures still fail closed for status-only callbacks.
    let forged = request(&socket, &statuses_only_body(), "gateway-token", false).await;
    assert_eq!(status(&forged), 401);
    server.shutdown().await.unwrap();
    unsafe {
        std::env::remove_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET");
    }
}

#[tokio::test]
async fn signed_mixed_batch_queues_only_text_and_acks_after_acceptance() {
    let _lock = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET", "ipc-app-secret");
    }
    let directory = tempdir().unwrap();
    let socket = directory.path().join("webhook.sock");
    let mut server = start_server(&socket).await;
    let mut inbound = server.take_inbound();
    let request_task = tokio::spawn({
        let socket = socket.clone();
        async move { request(&socket, &mixed_body(), "gateway-token", true).await }
    });
    let pending = inbound.recv().await.unwrap();
    assert!(!request_task.is_finished(), "ACK must wait for acceptance");
    let (event, acceptance) = pending.into_parts();
    assert_eq!(event.body.len(), 16);
    assert!(acceptance.try_start());
    acceptance.finish(EventAcceptance::Accepted);
    assert_eq!(status(&request_task.await.unwrap()), 200);
    // The status callback and the image message are never forwarded.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), inbound.recv())
            .await
            .is_err()
    );
    server.shutdown().await.unwrap();
    unsafe {
        std::env::remove_var("EMO_TEST_WHATSAPP_IPC_APP_SECRET");
    }
}
