use emo_core::{EmoError, EmoResult};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) const RECORD_SEPARATOR: char = '\u{1e}';
pub(crate) const MAX_SIGNALR_FRAME_BYTES: usize = 2 * 1024 * 1024;
const MAX_BATCH_FRAMES: usize = 128;

pub(crate) enum HubFrame {
    Invocation {
        invocation_id: Option<String>,
        target: String,
        arguments: Vec<Value>,
    },
    Close,
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireFrame {
    #[serde(rename = "type")]
    kind: u8,
    invocation_id: Option<String>,
    target: Option<String>,
    #[serde(default)]
    arguments: Vec<Value>,
}

pub(crate) fn handshake() -> &'static str {
    "{\"protocol\":\"json\",\"version\":1}\u{1e}"
}
pub(crate) fn encode_ping() -> &'static str {
    "{\"type\":6}\u{1e}"
}

pub(crate) fn encode_client_result(invocation_id: &str, result: Value) -> EmoResult<String> {
    if !reference(invocation_id, 256) {
        return Err(invalid_frame());
    }
    Ok(format!(
        "{}{RECORD_SEPARATOR}",
        json!({"type":3,"invocationId":invocation_id,"result":result})
    ))
}

fn invalid_frame() -> EmoError {
    EmoError::Channel("Teams received an invalid SignalR frame".into())
}

pub(crate) fn parse_frames(buffer: &mut String, chunk: &str) -> EmoResult<Vec<HubFrame>> {
    if buffer.len().saturating_add(chunk.len()) > MAX_SIGNALR_FRAME_BYTES {
        return Err(invalid_frame());
    }
    buffer.push_str(chunk);
    let mut frames = Vec::new();
    let mut consumed = 0;
    for frame in buffer.split_inclusive(RECORD_SEPARATOR) {
        let Some(body) = frame.strip_suffix(RECORD_SEPARATOR) else {
            break;
        };
        if frames.len() == MAX_BATCH_FRAMES {
            return Err(invalid_frame());
        }
        let wire: WireFrame = serde_json::from_str(body).map_err(|_| invalid_frame())?;
        frames.push(match wire.kind {
            1 => HubFrame::Invocation {
                invocation_id: wire.invocation_id,
                target: wire.target.ok_or_else(invalid_frame)?,
                arguments: wire.arguments,
            },
            7 => HubFrame::Close,
            _ => HubFrame::Other,
        });
        consumed += frame.len();
    }
    buffer.drain(..consumed);
    Ok(frames)
}

pub(crate) fn reference(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && !matches!(value, "." | "..")
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'@' | b';' | b'=')
        })
}

/// Short-lived ACS protocol frame. Never render server-controlled contents.
pub struct ActivityFrame {
    value: Value,
    invocation_id: Option<String>,
}

impl ActivityFrame {
    pub fn new(value: Value, invocation_id: Option<String>) -> Self {
        Self {
            value,
            invocation_id,
        }
    }
    pub(crate) fn payload(&self) -> Option<&Value> {
        self.value.get("payload")
    }
    pub(crate) fn invocation_id(&self) -> Option<&str> {
        self.invocation_id.as_deref()
    }
    pub(crate) fn is_invoke(&self) -> bool {
        self.value.get("type").and_then(Value::as_str) == Some("invoke")
    }

    pub(crate) fn has_text_message(&self) -> bool {
        self.payload().is_some_and(|payload| {
            payload.get("type").and_then(Value::as_str) == Some("message")
                && payload
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
        })
    }

    pub(crate) fn validate(&self, bot_key: &str) -> EmoResult<()> {
        if self.value.get("protocolVersion").and_then(Value::as_u64) != Some(1)
            || !self
                .value
                .get("botKey")
                .and_then(Value::as_str)
                .is_some_and(|id| id.eq_ignore_ascii_case(bot_key))
            || !self.invocation_id().is_some_and(|id| reference(id, 256))
            || !self.payload().is_some_and(Value::is_object)
            || !matches!(
                self.value.get("type").and_then(Value::as_str),
                Some("activity" | "invoke")
            )
        {
            return Err(invalid_frame());
        }
        self.envelope_id().map(|_| ())
    }

    fn envelope_id(&self) -> EmoResult<&str> {
        self.value
            .get("envelopeId")
            .and_then(Value::as_str)
            .filter(|id| reference(id, 256))
            .ok_or_else(invalid_frame)
    }

    pub(crate) fn reply_frame(&self, status: u16, body: Option<Value>) -> EmoResult<Value> {
        let mut reply =
            json!({"protocolVersion":1,"envelopeId":self.envelope_id()?,"status":status});
        if let Some(body) = body {
            reply["body"] = body;
        }
        Ok(reply)
    }
}

impl std::fmt::Debug for ActivityFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TeamsActivityFrame(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_split_and_batched_hub_frames_with_bounds() {
        let mut buffer = String::new();
        assert!(
            parse_frames(&mut buffer, "{\"type\":6}")
                .unwrap()
                .is_empty()
        );
        let frames = parse_frames(&mut buffer, "\u{1e}{\"type\":7}\u{1e}{").unwrap();
        assert!(matches!(
            frames.as_slice(),
            [HubFrame::Other, HubFrame::Close]
        ));
        assert_eq!(buffer, "{");
        assert!(
            parse_frames(&mut String::new(), &"x".repeat(MAX_SIGNALR_FRAME_BYTES + 1)).is_err()
        );
        assert!(
            parse_frames(
                &mut String::new(),
                &encode_ping().repeat(MAX_BATCH_FRAMES + 1)
            )
            .is_err()
        );
    }

    #[test]
    fn activity_result_uses_server_invocation_and_envelope_ids() {
        let frame = ActivityFrame::new(
            json!({"protocolVersion":1,"type":"activity","botKey":"test","envelopeId":"pod:env-1","payload":{"text":"private-body"}}),
            Some("7".into()),
        );
        assert!(frame.validate("TEST").is_ok());
        assert!(frame.validate("other").is_err());
        let encoded = encode_client_result("7", frame.reply_frame(200, None).unwrap()).unwrap();
        let result: Value =
            serde_json::from_str(encoded.strip_suffix(RECORD_SEPARATOR).unwrap()).unwrap();
        assert_eq!(
            result,
            json!({"type":3,"invocationId":"7","result":{"protocolVersion":1,"envelopeId":"pod:env-1","status":200}})
        );
        assert!(!format!("{frame:?}").contains("private-body"));
        assert!(!encoded.contains("private-body"));
    }
}
