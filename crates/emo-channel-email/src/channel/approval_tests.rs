use super::*;

// Compare only digests; don't print snapshots or mail fields on failure.
#[test]
fn commitment_distinguishes_every_reviewed_field() {
    let fixture = || PendingSend {
        account_id: "acct_1".into(),
        request: EmailSendRequest {
            from: Some("owner@example.test".into()),
            to: vec!["a@example.test".into(), "b@example.test".into()],
            cc: vec!["c@example.test".into()],
            bcc: vec!["d@example.test".into()],
            subject: Some("s".into()),
            thread: Some("email:msg:1".into()),
            attachments: Vec::new(),
            confirm: None,
            draft: None,
        },
        parent: Some(ThreadTarget {
            account_id: "acct_1".into(),
            rfc_message_id: "id".into(),
            references: vec!["ref1".into(), "ref2".into()],
            from: None,
            reply_to: Vec::new(),
        }),
        body_hash: hash_bytes(b"a"),
        attachments: vec![format!("file:{}", hash_bytes(b"b"))],
        expires_at_ms: 100,
        deadline: Instant::now(),
        approval: None,
    };
    let expected = approval_binding("draft-1", &fixture());
    assert_ne!(expected, approval_binding("draft-2", &fixture()));
    let check = |mutate: fn(&mut PendingSend)| {
        let mut modified = fixture();
        mutate(&mut modified);
        assert_ne!(expected, approval_binding("draft-1", &modified));
    };
    check(|p| p.account_id.push('x'));
    check(|p| p.request.from = Some("other@example.test".into()));
    check(|p| p.request.to.reverse());
    check(|p| std::mem::swap(&mut p.request.cc, &mut p.request.bcc));
    check(|p| p.request.cc.clear());
    check(|p| p.request.bcc.clear());
    check(|p| p.request.subject = Some(String::new()));
    check(|p| p.body_hash = hash_bytes(b"b"));
    check(|p| p.attachments[0] = format!("renamed:{}", hash_bytes(b"b")));
    check(|p| p.attachments[0] = format!("file:{}", hash_bytes(b"c")));
    check(|p| p.request.thread = Some("email:msg:2".into()));
    check(|p| p.parent.as_mut().unwrap().rfc_message_id.push('x'));
    check(|p| p.parent.as_mut().unwrap().references.reverse());
    check(|p| p.expires_at_ms += 1);
}
