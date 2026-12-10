//! Matrix contract pilot entrypoint. No real platform operations are enabled.

use std::{env, io};

use emo_plugin_host::{
    MAX_FRAME_BYTES, PROTOCOL_VERSION_V1, ProtocolRequest, ProtocolResponse, read_protocol_frame,
    zeroize_json_strings,
};
use emo_plugin_matrix_pilot::{HOMESERVER_ENV, MatrixConfig};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use zeroize::{Zeroize, Zeroizing};

#[cfg(feature = "sync-fixture")]
mod sync_fixture;
#[cfg(feature = "synthetic-fixture")]
mod synthetic;

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    #[cfg(feature = "synthetic-fixture")]
    let mut fixture = synthetic::Fixture::from_env();
    #[cfg(feature = "sync-fixture")]
    let mut sync = sync_fixture::SyncFixture::from_env();
    let mut input = tokio::io::stdin();
    let mut output = tokio::io::stdout();
    while let Some(frame) = read_protocol_frame(&mut input).await? {
        let (mut reply, stop) = match serde_json::from_slice::<ProtocolRequest>(&frame) {
            Ok(mut request) => {
                let mut result = Value::Null;
                let (code, stop) = if request.protocol_version != PROTOCOL_VERSION_V1 {
                    (Some("unsupported_protocol"), false)
                } else {
                    match request.method.as_str() {
                        "channel.next_event" => match poll_wait_ms(&request.params) {
                            Some(wait_ms) => {
                                #[cfg(feature = "sync-fixture")]
                                let sync_result = sync.poll(wait_ms).await;
                                #[cfg(not(feature = "sync-fixture"))]
                                let sync_result: Option<
                                    Result<Value, &str>,
                                > = {
                                    let _ = wait_ms;
                                    None
                                };
                                #[cfg(feature = "synthetic-fixture")]
                                let polled = sync_result.or_else(|| fixture.next_event().map(Ok));
                                #[cfg(not(feature = "synthetic-fixture"))]
                                let polled = sync_result;
                                match polled {
                                    Some(Ok(event)) => {
                                        result = event;
                                        (None, false)
                                    }
                                    Some(Err(error)) => (Some(error), false),
                                    None => (Some(receive_stub()), false),
                                }
                            }
                            None => (Some("bad_params"), false),
                        },
                        // TODO: a future sender must preserve host authorization
                        // and enforce an explicit pilot-local destination grant.
                        // No direct stdio caller can send with this pilot.
                        "channel.send_text" => (Some("not_permitted"), false),
                        "shutdown" if request.params.is_null() => (None, true),
                        "shutdown" => (Some("bad_params"), false),
                        _ => (Some("unsupported_method"), false),
                    }
                };
                // In particular, never decode or transfer a refused send's text.
                zeroize_json_strings(&mut request.params);
                request.method.zeroize();
                (response(request.request_id, code, result), stop)
            }
            Err(_) => (response(0, Some("bad_request"), Value::Null), false),
        };
        drop(frame);
        let encoded = serde_json::to_vec(&reply);
        zeroize_json_strings(&mut reply.result);
        let mut encoded = Zeroizing::new(encoded?);
        if encoded.len() >= MAX_FRAME_BYTES {
            return Err(io::Error::other("pilot response too large"));
        }
        encoded.push(b'\n');
        output.write_all(&encoded).await?;
        output.flush().await?;
        if stop {
            break;
        }
    }
    Ok(())
}

fn poll_wait_ms(params: &Value) -> Option<u64> {
    let object = params.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object.get("wait_ms")?.as_u64()
}

fn receive_stub() -> &'static str {
    match env::var(HOMESERVER_ENV) {
        Err(env::VarError::NotPresent) => "missing_config",
        Ok(origin) if MatrixConfig::parse(&origin).is_some() => {
            // TODO: implement bounded, room-filtered /sync with a separately
            // reviewed authorization and privacy model. No poll runs today.
            "connect_failed"
        }
        _ => "invalid_config",
    }
}

fn response(request_id: u64, error_code: Option<&str>, result: Value) -> ProtocolResponse {
    ProtocolResponse {
        protocol_version: PROTOCOL_VERSION_V1,
        request_id,
        ok: error_code.is_none(),
        result,
        error_code: error_code.map(str::to_owned),
    }
}
