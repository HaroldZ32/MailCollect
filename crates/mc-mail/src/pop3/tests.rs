//! Adapter tests: one fake server per contract clause.
//!
//! Every case drives the real client over a real loopback socket (plain or TLS),
//! so the wire dialogue, the cursor and the error mapping are exercised
//! together. The fake server records what it received, which is how the
//! read-only and "no folder command" promises are proven rather than asserted in
//! prose.

use std::collections::BTreeMap;

use crate::account::MailAccount;
use crate::errors::MailErrorCode;
use crate::types::{FetchOptions, MailProvider, MailSource, SyncCursor};

use super::Pop3Source;
use super::fake::{
    FIXTURE_CA_PEM, FIXTURE_OTHER_CA_PEM, FakeMessage, FakePlan, FakePop3, tls_server_config,
    write_ca,
};

/// A minimal well-formed message.
fn message(subject: &str, extra: &str) -> Vec<u8> {
    format!(
        "From: \"Ann Lee\" <ann@example.com>\r\n\
To: me@example.com\r\n\
Subject: {subject}\r\n\
Date: Tue, 10 Nov 2026 09:30:00 +0800\r\n\
Message-ID: <{subject}@example.com>\r\n\
{extra}\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
body of {subject}\r\n"
    )
    .into_bytes()
}

fn mailbox(uidls: &[&str]) -> Vec<FakeMessage> {
    uidls
        .iter()
        .map(|uidl| FakeMessage::new(uidl, message(uidl, "")))
        .collect()
}

fn account(server: &FakePop3, extra: &[(&str, &str)]) -> MailAccount {
    let mut config = BTreeMap::from([
        ("host".to_owned(), "127.0.0.1".to_owned()),
        ("port".to_owned(), server.port().to_string()),
        ("tls".to_owned(), "false".to_owned()),
        ("timeoutMs".to_owned(), "3000".to_owned()),
        ("user".to_owned(), "me@example.com".to_owned()),
    ]);
    for (key, value) in extra {
        config.insert((*key).to_owned(), (*value).to_owned());
    }
    MailAccount::new(
        "acc-1",
        MailProvider::Pop3,
        "me@example.com",
        config,
        "hunter2",
    )
}

fn source(server: &FakePop3) -> Pop3Source {
    Pop3Source::new(account(server, &[])).expect("source")
}

#[tokio::test]
async fn first_fetch_reports_every_message_newest_first() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1", "u2", "u3"])));
    let result = source(&server)
        .fetch(FetchOptions::default())
        .await
        .expect("fetch");

    assert_eq!(result.emails.len(), 3);
    let uids: Vec<&str> = result
        .emails
        .iter()
        .map(|email| email.uid.as_str())
        .collect();
    assert_eq!(uids, vec!["u3", "u2", "u1"], "newest message number first");
    assert!(!result.has_more);
    assert!(result.cursor.is_some());
    assert!(
        result.received_at_by_uid.is_empty(),
        "POP3 has no server arrival time"
    );
    assert_eq!(result.emails[0].subject, "u3");
    assert_eq!(
        result.emails[0].sent_at.to_rfc3339(),
        "2026-11-10T01:30:00+00:00",
        "sent_at is the Date header's instant (the shared parser normalises \
         the offset, not the instant)"
    );
}

#[tokio::test]
async fn a_second_pass_with_the_cursor_retrieves_nothing() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1", "u2"])));
    let source = source(&server);
    let first = source.fetch(FetchOptions::default()).await.expect("first");
    let cursor = first.cursor.expect("cursor");
    let retrievals_before = retr_count(&server);

    let second = source
        .fetch(FetchOptions {
            since: Some(cursor.clone()),
            ..FetchOptions::default()
        })
        .await
        .expect("second");

    assert!(
        second.emails.is_empty(),
        "UIDLs already seen are not fetched"
    );
    assert_eq!(second.cursor.as_ref(), Some(&cursor), "cursor is stable");
    assert_eq!(retr_count(&server), retrievals_before, "no RETR was issued");
}

#[tokio::test]
async fn renumbering_after_a_delete_does_not_reimport_old_mail() {
    // u1 is deleted on the server between the two passes: every message number
    // of the survivors shifts down by one, and only the UIDL set can tell the
    // adapter that u2/u3 are already imported.
    let first_server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1", "u2", "u3"])));
    let first = source(&first_server)
        .fetch(FetchOptions::default())
        .await
        .expect("first pass");
    let cursor = first.cursor.expect("cursor");

    let second_server = FakePop3::start(FakePlan::with_messages(mailbox(&["u2", "u3", "u4"])));
    let second = Pop3Source::new(account(&second_server, &[]))
        .expect("source")
        .fetch(FetchOptions {
            since: Some(cursor),
            ..FetchOptions::default()
        })
        .await
        .expect("second pass");

    let uids: Vec<&str> = second
        .emails
        .iter()
        .map(|email| email.uid.as_str())
        .collect();
    assert_eq!(uids, vec!["u4"], "only the genuinely new message");
    assert!(!second.has_more);
}

#[tokio::test]
async fn the_limit_returns_the_newest_batch_and_flags_more() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1", "u2", "u3"])));
    let result = source(&server)
        .fetch(FetchOptions {
            limit: Some(1),
            ..FetchOptions::default()
        })
        .await
        .expect("fetch");

    assert_eq!(result.emails.len(), 1);
    assert_eq!(result.emails[0].uid, "u3");
    assert!(result.has_more, "two older messages remain");

    // The next bounded pass continues with the unseen ones, still UIDL-deduped.
    let next = source(&server)
        .fetch(FetchOptions {
            since: result.cursor,
            limit: Some(2),
            ..FetchOptions::default()
        })
        .await
        .expect("fetch");
    let uids: Vec<&str> = next.emails.iter().map(|email| email.uid.as_str()).collect();
    assert_eq!(uids, vec!["u2", "u1"]);
    assert!(!next.has_more);
}

#[tokio::test]
async fn folder_id_is_ignored_not_rejected() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1"])));
    let result = source(&server)
        .fetch(FetchOptions {
            folder_id: Some("Sent".to_owned()),
            ..FetchOptions::default()
        })
        .await
        .expect("POP3 answers with its only mailbox");

    assert_eq!(result.emails.len(), 1);
    assert!(
        !server
            .verbs()
            .iter()
            .any(|verb| verb == "SELECT" || verb == "LIST" || verb == "EXAMINE"),
        "no folder command exists in POP3: {:?}",
        server.verbs()
    );
}

#[tokio::test]
async fn the_session_is_strictly_read_only() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1", "u2"])));
    source(&server)
        .fetch(FetchOptions::default())
        .await
        .expect("fetch");

    let verbs = server.verbs();
    for verb in &verbs {
        assert!(
            matches!(
                verb.as_str(),
                "USER" | "PASS" | "STAT" | "UIDL" | "RETR" | "QUIT"
            ),
            "unexpected command {verb} in {verbs:?}"
        );
    }
    assert!(!verbs.contains(&"DELE".to_owned()), "never deletes");
    assert!(verbs.contains(&"QUIT".to_owned()), "closes cleanly");
}

#[tokio::test]
async fn a_damaged_message_is_burned_into_the_cursor() {
    // `nohdr` has no header block and no blank line, which is the one shape
    // mail-parser refuses; a real mailbox can hold a message like this.
    let messages = vec![
        FakeMessage::new("bad", b"nohdr".to_vec()),
        FakeMessage::new("good", message("good", "")),
    ];
    let server = FakePop3::start(FakePlan::with_messages(messages));
    let source = source(&server);
    let first = source.fetch(FetchOptions::default()).await.expect("fetch");

    assert_eq!(first.emails.len(), 1, "the damaged message is skipped");
    assert_eq!(first.emails[0].uid, "good");
    assert!(
        first
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.as_str().contains("bad")),
        "the unparsable UIDL is still recorded so it is not retried forever"
    );

    let second = source
        .fetch(FetchOptions {
            since: first.cursor,
            ..FetchOptions::default()
        })
        .await
        .expect("second");
    assert!(second.emails.is_empty());
}

#[tokio::test]
async fn dot_stuffed_lines_survive_the_retrieval() {
    let body = b"From: a@example.com\r\nSubject: dots\r\nDate: Tue, 10 Nov 2026 09:30:00 +0800\r\n\r\nbefore\r\n.hidden\r\n..two\r\nafter\r\n".to_vec();
    let server = FakePop3::start(FakePlan::with_messages(vec![FakeMessage::new("u1", body)]));
    let result = source(&server)
        .fetch(FetchOptions::default())
        .await
        .expect("fetch");

    let text = &result.emails[0].body_text;
    assert!(text.contains(".hidden"), "one dot restored: {text:?}");
    assert!(text.contains("..two"), "two dots stay two dots: {text:?}");
}

#[tokio::test]
async fn a_uidl_containing_a_dot_is_neither_dropped_nor_refetched() {
    // RFC 1939 §7 permits '.' in a unique-id. Dropping such a row would leave
    // the message permanently invisible: never fetched, never in the cursor.
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["a.b", "plain"])));
    let source = source(&server);

    let first = source
        .fetch(FetchOptions::default())
        .await
        .expect("first pass");
    let uids: Vec<&str> = first
        .emails
        .iter()
        .map(|email| email.uid.as_str())
        .collect();
    assert!(uids.contains(&"a.b"), "dotted UIDL was listed: {uids:?}");
    let cursor = first.cursor.clone().expect("cursor");
    assert!(
        cursor.as_str().contains("a.b"),
        "dotted UIDL reached the cursor: {}",
        cursor.as_str()
    );

    let retrievals_before = retr_count(&server);
    let second = source
        .fetch(FetchOptions {
            since: Some(cursor),
            ..FetchOptions::default()
        })
        .await
        .expect("second pass");
    assert!(second.emails.is_empty(), "nothing is refetched");
    assert_eq!(
        retr_count(&server),
        retrievals_before,
        "the dotted UIDL is not retrieved again"
    );
}

#[tokio::test]
async fn a_rejected_login_name_is_an_auth_error() {
    // F2: `USER -ERR` used to surface as a protocol failure ("无法识别的响应");
    // a wrong login NAME is a credential problem.
    let mut plan = FakePlan::with_messages(Vec::new());
    plan.user = "someone-else@example.com".to_owned();
    let server = FakePop3::start(plan);

    let error = source(&server)
        .verify()
        .await
        .expect_err("USER is rejected");

    assert_eq!(error.code(), MailErrorCode::Auth, "{}", error.message());
    assert!(!error.retryable());
    assert!(!error.message().contains("hunter2"), "{}", error.message());
    assert!(!error.message().contains("无法识别"), "{}", error.message());
    assert_eq!(server.connections(), 1, "an auth rejection is not retried");
}

#[tokio::test]
async fn an_auth_failure_is_typed_and_never_echoes_the_password() {
    let mut plan = FakePlan::with_messages(Vec::new());
    plan.pass_error = Some("-ERR [AUTH] invalid password hunter2".to_owned());
    let server = FakePop3::start(plan);

    let error = source(&server)
        .fetch(FetchOptions::default())
        .await
        .expect_err("rejected login");

    assert_eq!(error.code(), MailErrorCode::Auth);
    assert!(
        !error.retryable(),
        "re-typing the same password cannot help"
    );
    assert!(!error.message().contains("hunter2"), "{}", error.message());
    assert!(error.message().contains("***"), "{}", error.message());
    assert_eq!(server.connections(), 1, "an auth rejection is not retried");
}

#[tokio::test]
async fn a_dropped_connection_is_retried_with_a_backoff() {
    let mut plan = FakePlan::with_messages(mailbox(&["u1"]));
    plan.drop_connections = 2;
    let server = FakePop3::start(plan);
    let account = account(&server, &[("retries", "3"), ("backoffMs", "10")]);

    let outcome = Pop3Source::new(account)
        .expect("source")
        .verify()
        .await
        .expect("third attempt succeeds");

    assert_eq!(server.connections(), 3, "two drops, then a served session");
    assert!(outcome.detail.contains("1 封"), "{}", outcome.detail);
}

#[tokio::test]
async fn a_silent_server_times_out_as_a_typed_network_error() {
    let mut plan = FakePlan::with_messages(Vec::new());
    plan.silent = true;
    let server = FakePop3::start(plan);
    let account = account(&server, &[("timeoutMs", "200"), ("retries", "0")]);

    let error = Pop3Source::new(account)
        .expect("source")
        .verify()
        .await
        .expect_err("no greeting");

    assert_eq!(error.code(), MailErrorCode::Network);
    assert!(error.retryable());
    assert!(error.message().contains("超时"), "{}", error.message());
    assert!(!error.message().contains("hunter2"));
}

#[tokio::test]
async fn retries_are_bounded() {
    let mut plan = FakePlan::with_messages(Vec::new());
    plan.drop_connections = 10;
    let server = FakePop3::start(plan);
    let account = account(&server, &[("retries", "1"), ("backoffMs", "1")]);

    let error = Pop3Source::new(account)
        .expect("source")
        .verify()
        .await
        .expect_err("every attempt is dropped");

    assert_eq!(error.code(), MailErrorCode::Network);
    assert_eq!(
        server.connections(),
        2,
        "one initial attempt plus exactly one retry"
    );
}

#[tokio::test]
async fn get_message_reads_one_message_by_uidl() {
    let server = FakePop3::start(FakePlan::with_messages(vec![
        FakeMessage::new("u1", message("u1", "")),
        FakeMessage::new("u2", message("u2", "")),
    ]));
    let body = source(&server)
        .get_message(crate::types::MessageRef::new("u2"))
        .await
        .expect("read one message");

    assert_eq!(body.id, "u2");
    assert_eq!(body.folder_id, None, "POP3 has no folder scope");
    assert_eq!(body.subject, "u2");
    assert_eq!(body.from_email, "ann@example.com");
    assert!(body.text.contains("body of u2"), "{:?}", body.text);
    assert_eq!(body.received_at, None, "POP3 reports no arrival time");
    assert!(!body.is_read, "POP3 has no server read flag");
    assert!(body.attachments.is_empty());
}

#[tokio::test]
async fn get_message_and_get_attachment_round_trip_a_file() {
    let mut raw = message("with file", "");
    // Rebuild as multipart so the attachment list has one entry.
    let text = String::from_utf8(raw).expect("utf8 fixture");
    let head = text.split("\r\n\r\n").next().expect("headers").to_owned();
    raw = format!(
        "{head}\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
--b1\r\nContent-Type: text/plain\r\n\r\nsee attached\r\n\
--b1\r\nContent-Type: application/pdf\r\n\
Content-Disposition: attachment; filename=\"a.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\nJVBERi0=\r\n--b1--\r\n"
    )
    .into_bytes();
    let server = FakePop3::start(FakePlan::with_messages(vec![FakeMessage::new("u1", raw)]));
    let source = source(&server);

    let body = source
        .get_message(crate::types::MessageRef::new("u1"))
        .await
        .expect("read");
    assert_eq!(body.attachments.len(), 1);
    let attachment = &body.attachments[0];
    assert_eq!(attachment.filename, "a.pdf");
    assert_eq!(attachment.mime_type, "application/pdf");
    assert!(!attachment.inline);

    let data = source
        .get_attachment(crate::types::MessageRef::new("u1"), attachment.id.as_str())
        .await
        .expect("attachment bytes");
    assert_eq!(data.info.filename, "a.pdf");
    assert_eq!(data.content, b"%PDF-".to_vec());
}

#[tokio::test]
async fn reading_a_missing_uidl_is_a_typed_protocol_error() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1"])));
    let source = source(&server);

    let missing = source
        .get_message(crate::types::MessageRef::new("gone"))
        .await
        .expect_err("UIDL is not in the mailbox");
    assert_eq!(missing.code(), MailErrorCode::Protocol);
    assert!(missing.message().contains("gone"), "{}", missing.message());

    let empty = source
        .get_message(crate::types::MessageRef::new("  "))
        .await
        .expect_err("an empty UIDL is rejected before dialling");
    assert_eq!(empty.code(), MailErrorCode::Protocol);
}

#[tokio::test]
async fn a_bad_attachment_id_is_a_typed_protocol_error() {
    let server = FakePop3::start(FakePlan::with_messages(vec![FakeMessage::new(
        "u1",
        message("plain", ""),
    )]));
    let source = source(&server);
    let reference = crate::types::MessageRef::new("u1");

    for bad in ["not-a-number", "7"] {
        let error = source
            .get_attachment(reference.clone(), bad)
            .await
            .expect_err("invalid attachment id");
        assert_eq!(error.code(), MailErrorCode::Protocol, "{}", error.message());
        assert!(error.message().contains(bad), "{}", error.message());
    }
}

#[tokio::test]
async fn capabilities_pop3_lacks_stay_typed_unsupported() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1"])));
    let source = source(&server);
    let reference = crate::types::MessageRef::new("u1");

    for error in [
        source
            .set_flags(
                reference.clone(),
                crate::types::MessageFlagsPatch::default(),
            )
            .await
            .expect_err("flags"),
        source
            .search(crate::types::MailSearchQuery::default())
            .await
            .expect_err("search"),
        source
            .move_message(reference.clone(), "INBOX")
            .await
            .expect_err("move"),
        source
            .delete(reference.clone(), crate::types::DeleteOptions::default())
            .await
            .expect_err("delete"),
        source
            .append_sent(crate::types::SendRequest {
                mime: b"Subject: x\r\n\r\n".to_vec(),
                to: vec!["a@example.com".to_owned()],
                cc: Vec::new(),
                bcc: Vec::new(),
                from: "me@example.com".to_owned(),
                sent_folder_id: None,
            })
            .await
            .expect_err("append_sent"),
    ] {
        assert_eq!(
            error.code(),
            MailErrorCode::Unsupported,
            "{}",
            error.message()
        );
    }

    assert!(
        source
            .watch(std::sync::Arc::new(|| {}))
            .await
            .expect("watch")
            .is_none(),
        "POP3 has no push channel; that is Ok(None), not a failure"
    );
    assert!(
        server.commands().is_empty(),
        "no capability call dialled the server"
    );
}

#[tokio::test]
async fn list_folders_reports_one_inbox_without_connecting() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1"])));
    let folders = source(&server).list_folders().await.expect("folders");

    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0].id, super::POP3_INBOX_ID);
    assert_eq!(folders[0].role, crate::types::FolderRole::Inbox);
    assert_eq!(folders[0].unread_count, 0, "POP3 reports no read state");
    assert_eq!(server.connections(), 0);
}

#[tokio::test]
async fn verify_reports_the_identity_and_the_message_count() {
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1", "u2"])));
    let outcome = source(&server).verify().await.expect("verify");

    assert!(outcome.detail.contains("me@example.com"));
    assert!(outcome.detail.contains("2 封"), "{}", outcome.detail);
    assert_eq!(
        outcome.server.as_deref(),
        Some(format!("127.0.0.1:{}", server.port()).as_str())
    );
}

#[tokio::test]
async fn close_is_a_no_op() {
    source(&FakePop3::start(FakePlan::default()))
        .close()
        .await
        .expect("close");
}

#[tokio::test]
async fn a_tls_session_fetches_over_a_real_handshake() {
    let mut plan = FakePlan::with_messages(mailbox(&["u1"]));
    plan.tls = Some(tls_server_config());
    let server = FakePop3::start(plan);
    let ca = write_ca("trusted", FIXTURE_CA_PEM);
    let account = account(
        &server,
        &[("tls", "true"), ("caFile", ca.to_str().unwrap())],
    );

    let result = Pop3Source::new(account)
        .expect("tls source")
        .fetch(FetchOptions::default())
        .await
        .expect("fetch over rustls");

    assert_eq!(result.emails.len(), 1);
    assert_eq!(server.connections(), 1, "one TLS session");
}

#[tokio::test]
async fn an_untrusted_certificate_is_a_typed_protocol_error() {
    let mut plan = FakePlan::with_messages(mailbox(&["u1"]));
    plan.tls = Some(tls_server_config());
    let server = FakePop3::start(plan);
    // A CA bundle that does not contain the server's certificate: the handshake
    // must fail and must not be retried.
    let unrelated_ca = write_ca("unrelated", FIXTURE_OTHER_CA_PEM);
    let account = account(
        &server,
        &[
            ("tls", "true"),
            ("caFile", unrelated_ca.to_str().unwrap()),
            ("retries", "2"),
        ],
    );

    let error = Pop3Source::new(account)
        .expect("source")
        .verify()
        .await
        .expect_err("self-signed certificate is not trusted");

    assert_eq!(error.code(), MailErrorCode::Protocol, "{}", error.message());
    assert!(!error.retryable());
    assert!(error.message().contains("TLS"), "{}", error.message());
    assert_eq!(
        server.connections(),
        1,
        "a certificate error is not retried"
    );
}

#[tokio::test]
async fn tls_without_a_usable_bundle_fails_at_construction() {
    let account = MailAccount::new(
        "acc-1",
        MailProvider::Pop3,
        "me@example.com",
        BTreeMap::from([
            ("host".to_owned(), "127.0.0.1".to_owned()),
            ("tls".to_owned(), "true".to_owned()),
            ("caFile".to_owned(), "/nonexistent/ca.pem".to_owned()),
        ]),
        "hunter2",
    );

    let error = Pop3Source::new(account).expect_err("missing bundle");
    assert_eq!(error.code(), MailErrorCode::NotConfigured);
    assert!(error.message().contains("caFile"), "{}", error.message());
    assert!(!error.message().contains("hunter2"));
}

#[tokio::test]
async fn the_cursor_type_is_the_shared_one() {
    // Guards the wire shape the store persists: a `SyncCursor`, not a bespoke
    // struct, and a `v1:` value the v1.1 implementation also understands.
    let server = FakePop3::start(FakePlan::with_messages(mailbox(&["u1"])));
    let result = source(&server)
        .fetch(FetchOptions::default())
        .await
        .expect("fetch");
    let cursor: SyncCursor = result.cursor.expect("cursor");
    assert!(cursor.as_str().starts_with(super::CURSOR_PREFIX));
}

fn retr_count(server: &FakePop3) -> usize {
    server
        .verbs()
        .iter()
        .filter(|verb| verb.as_str() == "RETR")
        .count()
}
