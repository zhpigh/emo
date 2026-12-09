//! Minimal XML parsing for the official WeChat Customer Service callback.
//!
//! The official callback body is a small XML element with a fixed set of
//! fields. This parser extracts exactly the fields the official contract
//! defines and ignores everything else. It is not a general XML parser and
//! it never expands entities, so a hostile body cannot turn into an
//! allocation blow-up or an external reference.

/// The official callback fields this slice reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackEvent {
    /// The receiving identity. For a Customer Service callback this is the
    /// enterprise id.
    pub to_user_name: String,
    /// The moment the platform created the event.
    pub create_time: i64,
    /// The event kind. The official value for a message or event is
    /// `kf_msg_or_event`.
    pub event: String,
    /// The encrypted callback token. It must be presented to the official
    /// pull endpoint and is valid for ten minutes.
    pub token: String,
    /// The customer-service account that has new traffic.
    pub open_kfid: String,
}

/// Parse the decrypted official callback body.
///
/// Returns `None` when a required field is missing or malformed. The
/// official `MsgType` is `event` for this callback; a body that declares a
/// different type is not this contract and is refused rather than guessed at.
pub fn parse_callback_event(xml: &str) -> Option<CallbackEvent> {
    let to_user_name = field(xml, "ToUserName")?;
    let create_time = field(xml, "CreateTime")?.parse::<i64>().ok()?;
    let msg_type = field(xml, "MsgType")?;
    if msg_type != "event" {
        return None;
    }
    let event = field(xml, "Event")?;
    if event != "kf_msg_or_event" {
        return None;
    }
    let token = field(xml, "Token")?;
    let open_kfid = field(xml, "OpenKfId")?;
    if to_user_name.is_empty() || create_time <= 0 || token.is_empty() || open_kfid.is_empty() {
        return None;
    }
    Some(CallbackEvent {
        to_user_name,
        create_time,
        event,
        token,
        open_kfid,
    })
}

/// Extract one `<Name>...</Name>` field, unwrapping a CDATA section.
///
/// A field may appear at most once: a duplicate is ambiguous and is refused.
fn field(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let mut found: Option<String> = None;
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let value_start = start + open.len();
        let end = rest[value_start..].find(&close)?;
        let value = &rest[value_start..value_start + end];
        if found.is_some() {
            // A duplicated field is ambiguous.
            return None;
        }
        found = Some(unwrap_cdata(value));
        rest = &rest[value_start + end + close.len()..];
    }
    found
}

/// Unwrap a CDATA section, or return the trimmed text as is.
fn unwrap_cdata(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|value| value.strip_suffix("]]>"))
    {
        return inner.to_owned();
    }
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFICIAL_BODY: &str = r#"<xml>
   <ToUserName><![CDATA[ww12345678910]]></ToUserName>
   <CreateTime><![CDATA[1348831860]]></CreateTime>
   <MsgType><![CDATA[event]]></MsgType>
   <Event><![CDATA[kf_msg_or_event]]></Event>
   <Token><![CDATA[ENCApHxnGDNAVNY4AaSJKj4Tb5mwsEMzxhFmHVGcra996NR]]></Token>
   <OpenKfId><![CDATA[wkxxxxxxx]]></OpenKfId>
</xml>"#;

    #[test]
    fn the_official_callback_shape_parses() {
        let event = parse_callback_event(OFFICIAL_BODY).unwrap();
        assert_eq!(event.to_user_name, "ww12345678910");
        assert_eq!(event.create_time, 1348831860);
        assert_eq!(event.event, "kf_msg_or_event");
        assert_eq!(
            event.token,
            "ENCApHxnGDNAVNY4AaSJKj4Tb5mwsEMzxhFmHVGcra996NR"
        );
        assert_eq!(event.open_kfid, "wkxxxxxxx");
    }

    #[test]
    fn a_plain_text_field_parses_without_cdata() {
        let body = "<xml><ToUserName>ww1</ToUserName><CreateTime>10</CreateTime><MsgType>event</MsgType><Event>kf_msg_or_event</Event><Token>t</Token><OpenKfId>wk1</OpenKfId></xml>";
        let event = parse_callback_event(body).unwrap();
        assert_eq!(event.to_user_name, "ww1");
        assert_eq!(event.open_kfid, "wk1");
    }

    #[test]
    fn a_missing_or_malformed_field_is_refused() {
        for body in [
            "",
            "<xml></xml>",
            "<xml><ToUserName>ww1</ToUserName></xml>",
            "<xml><ToUserName>ww1</ToUserName><CreateTime>0</CreateTime><MsgType>event</MsgType><Event>kf_msg_or_event</Event><Token>t</Token><OpenKfId>wk1</OpenKfId></xml>",
            "<xml><ToUserName>ww1</ToUserName><CreateTime>not-a-number</CreateTime><MsgType>event</MsgType><Event>kf_msg_or_event</Event><Token>t</Token><OpenKfId>wk1</OpenKfId></xml>",
        ] {
            assert!(parse_callback_event(body).is_none(), "accepted {body}");
        }
    }

    #[test]
    fn another_message_type_is_refused_rather_than_guessed() {
        let body = OFFICIAL_BODY.replace("event", "text");
        assert!(parse_callback_event(&body).is_none());
    }

    #[test]
    fn another_event_kind_is_refused() {
        let body = OFFICIAL_BODY.replace("kf_msg_or_event", "kf_business_event");
        assert!(parse_callback_event(&body).is_none());
    }

    #[test]
    fn a_duplicated_field_is_refused() {
        let body = format!("{OFFICIAL_BODY}<OpenKfId><![CDATA[wk2]]></OpenKfId>");
        assert!(parse_callback_event(&body).is_none());
    }
}
