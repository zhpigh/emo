//! Official Xiaohongshu mini-program customer-service GET challenge.
//!
//! The official contract is `SHA1(concat(sort(token, timestamp, nonce)))` with
//! no separator. The accessible official pages do not define a timestamp
//! freshness window, nonce replay rules, or parameter character sets. Local
//! bounds below are defensive parser limits, not claims about platform rules.

use emo_webhook::AckResponse;
use sha1::{Digest, Sha1};
use subtle::ConstantTimeEq;

const MAX_QUERY_BYTES: usize = 8 * 1024;
const MAX_TIMESTAMP_BYTES: usize = 32;
const MAX_NONCE_BYTES: usize = 256;
const MAX_ECHOSTR_BYTES: usize = 1024;

pub(crate) struct Challenge {
    signature: [u8; 20],
    timestamp: String,
    nonce: String,
    echostr: String,
}

impl Challenge {
    pub(crate) fn parse(target: &str) -> Result<Self, ()> {
        if target.len() > MAX_QUERY_BYTES {
            return Err(());
        }
        let query = target.split_once('?').ok_or(())?.1;
        let mut signature = None;
        let mut timestamp = None;
        let mut nonce = None;
        let mut echostr = None;
        for pair in query.split('&') {
            let (raw_name, raw_value) = pair.split_once('=').ok_or(())?;
            let name = percent_decode(raw_name)?;
            let value = percent_decode(raw_value)?;
            match name.as_str() {
                "signature" => set_once(&mut signature, value)?,
                "timestamp" => set_once(&mut timestamp, value)?,
                "nonce" => set_once(&mut nonce, value)?,
                "echostr" => set_once(&mut echostr, value)?,
                _ => return Err(()),
            }
        }
        let signature = signature.ok_or(())?;
        if signature.len() != 40 || !signature.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(());
        }
        let mut decoded_signature = [0_u8; 20];
        for (index, byte) in decoded_signature.iter_mut().enumerate() {
            let offset = index * 2;
            *byte = u8::from_str_radix(&signature[offset..offset + 2], 16).map_err(|_| ())?;
        }
        let timestamp = timestamp.ok_or(())?;
        if timestamp.is_empty()
            || timestamp.len() > MAX_TIMESTAMP_BYTES
            || timestamp.chars().any(char::is_control)
        {
            return Err(());
        }
        let nonce = nonce.ok_or(())?;
        if nonce.is_empty() || nonce.len() > MAX_NONCE_BYTES || nonce.chars().any(char::is_control)
        {
            return Err(());
        }
        let echostr = echostr.ok_or(())?;
        if echostr.is_empty()
            || echostr.len() > MAX_ECHOSTR_BYTES
            || echostr.chars().any(char::is_control)
        {
            return Err(());
        }
        Ok(Self {
            signature: decoded_signature,
            timestamp,
            nonce,
            echostr,
        })
    }

    pub(crate) fn verify(&self, token: &[u8]) -> bool {
        let Ok(token) = std::str::from_utf8(token) else {
            return false;
        };
        let mut values = [token, self.timestamp.as_str(), self.nonce.as_str()];
        values.sort_unstable();
        // Hash each sorted component directly: building a concatenated String
        // would create another heap copy of the configured Token outside its
        // Zeroizing owner.
        let mut hasher = Sha1::new();
        for value in values {
            hasher.update(value.as_bytes());
        }
        let expected = hasher.finalize();
        expected.as_slice().ct_eq(&self.signature).into()
    }

    pub(crate) fn response(&self) -> AckResponse {
        AckResponse::text(200, self.echostr.clone())
    }
}

fn set_once(slot: &mut Option<String>, value: String) -> Result<(), ()> {
    if slot.replace(value).is_some() {
        Err(())
    } else {
        Ok(())
    }
}

fn percent_decode(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(());
                }
                let high = hex_value(bytes[index + 1]).ok_or(())?;
                let low = hex_value(bytes[index + 2]).ok_or(())?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(|_| ())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "token";
    const TIMESTAMP: &str = "1700000000";
    const NONCE: &str = "nonce";
    const SIGNATURE: &str = "bf37e74fc61ce5974ce58c68e55130b79b2578b9";

    fn target(signature: &str, echostr: &str) -> String {
        format!(
            "/v1/webhooks/xiaohongshu/main?signature={signature}&timestamp={TIMESTAMP}&nonce={NONCE}&echostr={echostr}"
        )
    }

    #[test]
    fn official_sha1_vector_verifies_and_echoes_unchanged() {
        let challenge = Challenge::parse(&target(SIGNATURE, "challenge-value")).unwrap();
        assert!(challenge.verify(TOKEN.as_bytes()));
        let response = challenge.response();
        assert_eq!(response.status, 200);
        assert_eq!(response.body.as_bytes(), b"challenge-value");
    }

    #[test]
    fn wrong_token_or_signature_is_rejected() {
        let challenge = Challenge::parse(&target(SIGNATURE, "challenge-value")).unwrap();
        assert!(!challenge.verify(b"other-token"));
        assert!(
            !Challenge::parse(&target("00".repeat(20).as_str(), "value"))
                .unwrap()
                .verify(TOKEN.as_bytes())
        );
    }

    #[test]
    fn missing_duplicate_unknown_malformed_and_oversized_parameters_fail_closed() {
        let valid = target(SIGNATURE, "value");
        for invalid in [
            "signature=only".to_owned(),
            valid.replace("&nonce=nonce", ""),
            format!("{valid}&nonce=second"),
            format!("{valid}&extra=value"),
            valid.replace("echostr=value", "echostr=%"),
            valid.replace("echostr=value", "echostr=%FF"),
            format!("{valid}{}", "x".repeat(MAX_QUERY_BYTES)),
        ] {
            assert!(Challenge::parse(&invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn percent_encoded_echo_is_decoded_once() {
        let challenge = Challenge::parse(&target(SIGNATURE, "a%2Bb%26c")).unwrap();
        assert!(challenge.verify(TOKEN.as_bytes()));
        assert_eq!(challenge.response().body.as_bytes(), b"a+b&c");
    }

    #[test]
    fn timestamp_freshness_is_not_invented() {
        // Official pages call this a timestamp but document no unit or expiry.
        // A correctly signed bounded value must not be rejected using a guessed
        // five-minute window.
        let mut values = ["1", NONCE, TOKEN];
        values.sort_unstable();
        let signature = hex::encode(Sha1::digest(values.concat()));
        let old_target = format!(
            "/v1/webhooks/xiaohongshu/main?signature={signature}&timestamp=1&nonce={NONCE}&echostr=value"
        );
        let challenge = Challenge::parse(&old_target).unwrap();
        assert!(challenge.verify(TOKEN.as_bytes()));
    }
}
