use async_trait::async_trait;
use emo_core::{EmoError, EmoResult, SecretBytes};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::gateway::{COMMAND_TIMEOUT, GatewayCommand, next_request_id};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    User(String),
    Group(String),
}

impl Destination {
    /// Canonical conversation id, matching the form produced for inbound
    /// callbacks.
    pub fn conversation_id(&self) -> String {
        match self {
            Destination::User(id) => format!("user:{id}"),
            Destination::Group(id) => format!("group:{id}"),
        }
    }
}

/// WeCom identifies a conversation by the user id or group chat id, and the
/// two use different `chat_type` values. Require an explicit prefix so a raw
/// id can never be routed to the wrong conversation type.
pub fn parse_destination(conversation_id: &str) -> EmoResult<Destination> {
    let (kind, id) = conversation_id.split_once(':').ok_or_else(|| {
        EmoError::InvalidInput("WeCom conversation id must start with user: or group:".into())
    })?;
    if id.is_empty() || id.contains(':') {
        return Err(EmoError::InvalidInput(
            "WeCom conversation id has an invalid destination".into(),
        ));
    }
    match kind {
        "user" => Ok(Destination::User(id.to_owned())),
        "group" => Ok(Destination::Group(id.to_owned())),
        _ => Err(EmoError::InvalidInput(
            "WeCom conversation id must start with user: or group:".into(),
        )),
    }
}

/// A passive reply must echo the callback `req_id`; a proactive push addresses
/// a conversation directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendTarget {
    Reply { req_id: String },
    Proactive(Destination),
}

#[async_trait]
pub trait WecomTransport: Send + Sync {
    async fn send_text(&self, target: SendTarget, text: &str) -> EmoResult<String>;

    async fn send_file(
        &self,
        target: SendTarget,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> EmoResult<String>;

    async fn download_file(&self, file_key: &str) -> EmoResult<Vec<u8>>;
}

/// Sends commands over the daemon's single long-connection socket. The body is
/// moved directly into the frame and never logged.
pub struct GatewayTransport {
    commands: mpsc::Sender<GatewayCommand>,
}

impl GatewayTransport {
    pub fn new(commands: mpsc::Sender<GatewayCommand>) -> Self {
        Self { commands }
    }

    async fn request(&self, cmd: &str, req_id: String, body: Value) -> EmoResult<()> {
        let (response, receiver) = oneshot::channel();
        self.commands
            .try_send(GatewayCommand {
                cmd: cmd.to_owned(),
                req_id,
                body,
                response,
            })
            .map_err(|_| EmoError::Channel("WeCom gateway command queue is full".into()))?;
        match tokio::time::timeout(COMMAND_TIMEOUT, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(EmoError::Channel(
                "WeCom gateway dropped the command response".into(),
            )),
            Err(_) => Err(EmoError::Channel("WeCom gateway command timed out".into())),
        }
    }
}

fn markdown_body(text: &str) -> Value {
    json!({
        "msgtype": "markdown",
        "markdown": { "content": text },
    })
}

#[async_trait]
impl WecomTransport for GatewayTransport {
    async fn send_text(&self, target: SendTarget, text: &str) -> EmoResult<String> {
        match target {
            SendTarget::Reply { req_id } => {
                self.request("aibot_respond_msg", req_id.clone(), markdown_body(text))
                    .await?;
                Ok(req_id)
            }
            SendTarget::Proactive(destination) => {
                let (chatid, chat_type) = match destination {
                    Destination::User(id) => (id, 1),
                    Destination::Group(id) => (id, 2),
                };
                let req_id = next_request_id("send");
                let body = json!({
                    "chatid": chatid,
                    "chat_type": chat_type,
                    "msgtype": "markdown",
                    "markdown": { "content": text },
                });
                self.request("aibot_send_msg", req_id.clone(), body).await?;
                Ok(req_id)
            }
        }
    }

    async fn send_file(
        &self,
        _target: SendTarget,
        _file_name: &str,
        _bytes: &SecretBytes,
    ) -> EmoResult<String> {
        Err(EmoError::Channel(
            "WeCom intelligent-bot long connection does not support file sends in emo".into(),
        ))
    }

    async fn download_file(&self, _file_key: &str) -> EmoResult<Vec<u8>> {
        Err(EmoError::Channel(
            "WeCom inbound media download is not implemented in emo".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_ids_require_an_explicit_kind() {
        assert_eq!(
            parse_destination("user:alice").unwrap(),
            Destination::User("alice".into())
        );
        assert_eq!(
            parse_destination("group:chat-1").unwrap(),
            Destination::Group("chat-1".into())
        );
        assert!(parse_destination("alice").is_err());
        assert!(parse_destination("channel:alice").is_err());
        assert!(parse_destination("user:").is_err());
        assert!(parse_destination("user:a:b").is_err());
        assert_eq!(
            Destination::User("alice".into()).conversation_id(),
            "user:alice"
        );
        assert_eq!(
            Destination::Group("chat-1".into()).conversation_id(),
            "group:chat-1"
        );
    }

    #[test]
    fn markdown_body_carries_only_the_supplied_text() {
        assert_eq!(
            markdown_body("hello"),
            json!({
                "msgtype": "markdown",
                "markdown": { "content": "hello" },
            })
        );
    }

    #[test]
    fn file_sends_are_rejected_without_touching_a_socket() {
        let (sender, _receiver) = mpsc::channel(1);
        let transport = GatewayTransport::new(sender);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime
            .block_on(transport.send_file(
                SendTarget::Proactive(Destination::User("alice".into())),
                "report.pdf",
                &SecretBytes::from_text("body"),
            ))
            .unwrap_err();
        assert!(error.to_string().contains("does not support file sends"));
    }
}
