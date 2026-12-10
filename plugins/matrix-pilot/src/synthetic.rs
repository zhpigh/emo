//! Test-only, local fixture. Never read a caller-supplied message body.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use emo_core::{Envelope, MessageKind, hash_bytes};
use serde_json::{Value, json};
use zeroize::Zeroizing;

pub(super) enum Fixture {
    Off,
    Pending,
    Idle,
}

impl Fixture {
    pub(super) fn from_env() -> Self {
        // This variable is not in the normal plugin manifest. Both a special
        // build and an explicit install-time environment grant are required.
        if std::env::var("EMO_MATRIX_PILOT_SYNTHETIC_FIXTURE").as_deref() == Ok("1") {
            Self::Pending
        } else {
            Self::Off
        }
    }

    pub(super) fn next_event(&mut self) -> Option<Value> {
        match self {
            Self::Off => None,
            Self::Idle => Some(Value::Null),
            Self::Pending => {
                *self = Self::Idle;
                let mut nonce = Zeroizing::new([0; 32]);
                if getrandom::fill(nonce.as_mut()).is_err() {
                    *self = Self::Off;
                    return None;
                }
                let body = Zeroizing::new(hash_bytes(nonce.as_ref()));
                let envelope = Envelope::new(
                    "matrix-pilot",
                    "!synthetic:example.invalid",
                    "synthetic-inbound-once",
                    "matrix-pilot-fixture",
                    MessageKind::Text,
                    body.len(),
                    None,
                    Vec::new(),
                );
                Some(json!({"envelope": envelope, "body_base64": STANDARD.encode(body.as_bytes())}))
            }
        }
    }
}
