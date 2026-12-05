//! Allocation-lifecycle canaries for email plaintext. The allocator inspects
//! buffers immediately before release; no message bytes are printed or persisted.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emo_channel_email::config::{EmailAccount, EmailConfig};
use emo_channel_email::transport::{AuthCredentials, Endpoint, mock};
use emo_core::{Channel, SecretBytes};

const PLAINTEXT_CANARY: &[u8] = b"EMAIL-ZEROIZE-CANARY-7f3a9c";
const ENCODED_CANARY: &[u8] = b"RU1BSUwtWkVST0laRS1DQU5BUlktN2YzYTlj";
static PLAINTEXT_LEAKED: AtomicBool = AtomicBool::new(false);
static ENCODED_LEAKED: AtomicBool = AtomicBool::new(false);

struct InspectingAllocator;

unsafe impl GlobalAlloc for InspectingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
            return std::ptr::null_mut();
        };
        let replacement = unsafe { System.alloc_zeroed(new_layout) };
        if replacement.is_null() {
            return replacement;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(pointer, replacement, layout.size().min(new_size));
            self.dealloc(pointer, layout);
        }
        replacement
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        let bytes = unsafe { std::slice::from_raw_parts(pointer, layout.size()) };
        if bytes
            .windows(PLAINTEXT_CANARY.len())
            .any(|window| window == PLAINTEXT_CANARY)
        {
            PLAINTEXT_LEAKED.store(true, Ordering::SeqCst);
        }
        if bytes
            .windows(ENCODED_CANARY.len())
            .any(|window| window == ENCODED_CANARY)
        {
            ENCODED_LEAKED.store(true, Ordering::SeqCst);
        }
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: InspectingAllocator = InspectingAllocator;

fn account() -> EmailAccount {
    EmailAccount {
        account_id: "zeroize".into(),
        imap: Endpoint {
            host: "imap.example.test".into(),
            port: 993,
            implicit_tls: true,
        },
        smtp: Endpoint {
            host: "smtp.example.test".into(),
            port: 465,
            implicit_tls: true,
        },
        credentials: AuthCredentials::OAuth2(SecretBytes::from_text("test-token")),
        from: "owner@example.test".into(),
        watched_folders: vec!["INBOX".into()],
        default_identity: true,
        external_recipients: BTreeSet::new(),
    }
}

#[tokio::test]
async fn inbound_and_outbound_plaintext_buffers_are_zeroized_before_release() {
    let inbound = emo_channel_email::RawEnvelope {
        folder: "INBOX".into(),
        uid: 1,
        raw: SecretBytes::from_text(format!(
            "From: sender@example.test\r\nTo: owner@example.test\r\nSubject: fixture\r\n\r\n{}\r\n",
            std::str::from_utf8(PLAINTEXT_CANARY).unwrap(),
        )),
    };
    let parsed = emo_channel_email::model::parse_raw_envelope(
        &inbound,
        "zeroize",
        1,
        emo_core::DEFAULT_MAX_MESSAGE_BYTES,
        None,
    )
    .unwrap();
    drop(parsed);
    drop(inbound);

    let config = EmailConfig {
        accounts: vec![account()],
        allow_attachments: true,
        ..EmailConfig::default()
    };
    let smtp = Arc::new(Mutex::new(mock::MockSmtpState::default()));
    let channel = emo_channel_email::EmailChannel::with_transports(
        config,
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector {
            state: Arc::clone(&smtp),
        }),
        Duration::from_millis(1),
    )
    .unwrap();
    let request = serde_json::json!({
        "from": "owner@example.test",
        "to": ["recipient@example.test"],
        "subject": "fixture"
    });
    let attachment = SecretBytes::new(PLAINTEXT_CANARY.to_vec());
    let prepared = channel
        .prepare_email(&request, &attachment, Some("fixture.bin"))
        .await
        .unwrap();
    channel
        .send_email_prepared(
            &prepared.conversation_id,
            &prepared.confirmation,
            &attachment,
            Some("fixture.bin"),
        )
        .await
        .unwrap();
    drop(channel);
    drop(smtp);
    drop(attachment);

    let malformed = vec![
        SecretBytes::new(
            b"From: sender@example.test\r\n\r\n\xffEMAIL-ZEROIZE-CANARY-7f3a9c"
                .as_slice()
                .to_vec(),
        ),
        SecretBytes::from_text(format!(
            "From: sender@example.test\r\nContent-Transfer-Encoding: base64\r\n\r\n{}!",
            std::str::from_utf8(ENCODED_CANARY).unwrap(),
        )),
        SecretBytes::from_text(format!(
            "From: sender@example.test\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n{}=ZZ",
            std::str::from_utf8(PLAINTEXT_CANARY).unwrap(),
        )),
    ];
    for raw in malformed {
        let raw = emo_channel_email::RawEnvelope {
            folder: "INBOX".into(),
            uid: 2,
            raw,
        };
        assert!(
            emo_channel_email::model::parse_raw_envelope(
                &raw,
                "zeroize",
                1,
                emo_core::DEFAULT_MAX_MESSAGE_BYTES,
                None,
            )
            .is_err()
        );
    }

    assert!(
        !PLAINTEXT_LEAKED.load(Ordering::SeqCst),
        "an email plaintext buffer reached the allocator without zeroization"
    );
    assert!(
        !ENCODED_LEAKED.load(Ordering::SeqCst),
        "an encoded email attachment buffer reached the allocator without zeroization"
    );
}
