//! WeCom reference channel plugin.
//!
//! The executable owns the existing official Intelligent Bot adapter and speaks
//! only the versioned newline-delimited host protocol. It never logs plaintext
//! or credentials.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_wecom::from_env;
use emo_core::{Channel, EmoError, InboundMessage, MessageKind, SecretBytes};
use emo_plugin_host::{
    MAX_FRAME_BYTES, ProtocolRequest, ProtocolResponse, read_protocol_frame, zeroize_json_strings,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use zeroize::{Zeroize, Zeroizing};

type NextEventFuture = Pin<Box<dyn Future<Output = Option<InboundMessage>> + Send>>;

struct ChannelState {
    channel: Arc<dyn Channel>,
    connected: bool,
    // Keep an in-progress adapter poll alive across host polling timeouts so a
    // slow adapter step cannot cancel and lose an already-received event.
    pending_event: Option<NextEventFuture>,
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut channel: Option<ChannelState> = None;
    let mut shutting_down = false;

    while let Some(mut frame) = read_protocol_frame(&mut stdin).await? {
        let mut request: ProtocolRequest = match serde_json::from_slice::<ProtocolRequest>(&frame) {
            Ok(request) if request.protocol_version == 1 => request,
            _ => {
                frame.zeroize();
                write_response(
                    &mut stdout,
                    ProtocolResponse {
                        protocol_version: 1,
                        request_id: 0,
                        ok: false,
                        result: Value::Null,
                        error_code: Some("bad_request".into()),
                    },
                )
                .await?;
                continue;
            }
        };
        frame.zeroize();
        let (result, error_code) = match request.method.as_str() {
            "channel.next_event" => {
                zeroize_json_strings(&mut request.params);
                match ensure_channel(&mut channel, true).await {
                    Ok(()) => next_event(channel.as_mut().unwrap()).await,
                    Err(code) => (Value::Null, Some(code)),
                }
            }
            // WeCom sends use the gateway command queue, so the gateway
            // consumer must be running even when send is the first request.
            "channel.send_text" => match ensure_channel(&mut channel, true).await {
                Ok(()) => send_text(&channel.as_ref().unwrap().channel, request.params).await,
                Err(code) => {
                    zeroize_json_strings(&mut request.params);
                    (Value::Null, Some(code))
                }
            },
            "shutdown" => {
                zeroize_json_strings(&mut request.params);
                shutting_down = true;
                if let Some(state) = channel.take() {
                    state.channel.shutdown().await;
                }
                (Value::Null, None)
            }
            _ => {
                zeroize_json_strings(&mut request.params);
                (Value::Null, Some("unsupported_method".into()))
            }
        };
        write_response(
            &mut stdout,
            ProtocolResponse {
                protocol_version: 1,
                request_id: request.request_id,
                ok: error_code.is_none(),
                result,
                error_code,
            },
        )
        .await?;
        if shutting_down {
            break;
        }
    }
    if let Some(state) = channel {
        state.channel.shutdown().await;
    }
    Ok(())
}

async fn ensure_channel(slot: &mut Option<ChannelState>, connect: bool) -> Result<(), String> {
    if slot.is_none() {
        let channel = from_env()
            .map_err(|_| "invalid_config".to_owned())?
            .ok_or_else(|| "missing_config".to_owned())?;
        *slot = Some(ChannelState {
            channel,
            connected: false,
            pending_event: None,
        });
    }
    let state = slot.as_mut().unwrap();
    if connect && !state.connected {
        state
            .channel
            .connect()
            .await
            .map_err(|_| "connect_failed".to_owned())?;
        state.connected = true;
    }
    Ok(())
}

async fn next_event(state: &mut ChannelState) -> (Value, Option<String>) {
    if state.pending_event.is_none() {
        let channel = state.channel.clone();
        state.pending_event = Some(Box::pin(async move { channel.next_event().await }));
    }
    let wait = tokio::time::sleep(Duration::from_millis(900));
    tokio::pin!(wait);
    let event = tokio::select! {
        event = state.pending_event.as_mut().unwrap() => event,
        _ = &mut wait => return (Value::Null, None),
    };
    state.pending_event = None;
    match event {
        None => (Value::Null, None),
        Some(message) if message.envelope.kind != MessageKind::Text => (Value::Null, None),
        Some(message) => {
            let envelope = message.envelope;
            let mut body_base64 = BASE64.encode(message.body.as_bytes());
            let value = json!({"envelope": envelope, "body_base64": body_base64});
            body_base64.zeroize();
            (value, None)
        }
    }
}

async fn send_text(channel: &Arc<dyn Channel>, mut params: Value) -> (Value, Option<String>) {
    let conversation_id = match params.get("conversation_id").and_then(Value::as_str) {
        Some(value) if !value.is_empty() => value.to_owned(),
        _ => {
            zeroize_json_strings(&mut params);
            return (Value::Null, Some("bad_params".into()));
        }
    };
    let reply_to = params
        .get("reply_to")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let encoded = match params
        .as_object_mut()
        .and_then(|object| object.remove("text_base64"))
    {
        Some(Value::String(value)) => Zeroizing::new(value),
        _ => {
            zeroize_json_strings(&mut params);
            return (Value::Null, Some("bad_params".into()));
        }
    };
    zeroize_json_strings(&mut params);
    let bytes = match BASE64.decode(encoded.as_bytes()) {
        Ok(bytes) => bytes,
        Err(_) => return (Value::Null, Some("bad_params".into())),
    };
    let text = SecretBytes::new(bytes);
    match channel
        .send_text(&conversation_id, &text, reply_to.as_deref())
        .await
    {
        Ok(sent) => match serde_json::to_value(sent) {
            Ok(value) => (value, None),
            Err(_) => (Value::Null, Some("bad_response".into())),
        },
        Err(EmoError::NotPermitted) => (Value::Null, Some("not_permitted".into())),
        Err(_) => (Value::Null, Some("send_failed".into())),
    }
}

async fn write_response(
    stdout: &mut tokio::io::Stdout,
    mut response: ProtocolResponse,
) -> io::Result<()> {
    let serialized = serde_json::to_vec(&response);
    let mut bytes = match serialized {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(error) => {
            zeroize_json_strings(&mut response.result);
            if let Some(error_code) = &mut response.error_code {
                error_code.zeroize();
            }
            return Err(io::Error::new(io::ErrorKind::InvalidData, error));
        }
    };
    zeroize_json_strings(&mut response.result);
    if let Some(error_code) = &mut response.error_code {
        error_code.zeroize();
    }
    if bytes.len() >= MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "plugin response too large",
        ));
    }
    bytes.push(b'\n');
    stdout.write_all(&bytes).await?;
    stdout.flush().await
}
