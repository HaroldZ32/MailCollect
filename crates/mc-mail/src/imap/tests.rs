//! Adapter tests: one fake server per contract clause.
//!
//! Every case drives the real adapter over a real loopback socket (plain, TLS
//! or STARTTLS), so the wire dialogue, the cursor and the error mapping are
//! exercised together. The fake server records what it received, which is how
//! the `BODY.PEEK[]` (never `\Seen`) and `MOVE`/`COPY` choices are proven rather
//! than asserted in prose.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::account::MailAccount;
use crate::errors::MailErrorCode;
use crate::types::{
    DeleteOptions, FetchOptions, MailProvider, MailSearchQuery, MailSource, MessageFlagsPatch,
    MessageRef, SendRequest, SyncCursor, WatchCallback,
};

use super::ImapSource;
use super::fake::{
    FIXTURE_CA_PEM, FIXTURE_OTHER_CA_PEM, FakeFolder, FakeImap, FakePlan, tls_server_config,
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

fn folder(name: &str, special_use: Option<&str>, uid_validity: u32) -> FakeFolder {
    FakeFolder::new(name, special_use, uid_validity)
}

fn inbox_with(subjects: &[&str]) -> FakeFolder {
    let mut inbox = folder("INBOX", None, 7);
    for subject in subjects {
        inbox.push(message(subject, ""), &[]);
    }
    inbox
}

fn account(server: &FakeImap, extra: &[(&str, &str)]) -> MailAccount {
    let mut config = BTreeMap::from([
        ("host".to_owned(), "127.0.0.1".to_owned()),
        ("port".to_owned(), server.port().to_string()),
        ("tls".to_owned(), "false".to_owned()),
        ("timeoutMs".to_owned(), "3000".to_owned()),
        ("retries".to_owned(), "0".to_owned()),
        ("user".to_owned(), "me@example.com".to_owned()),
    ]);
    for (key, value) in extra {
        config.insert((*key).to_owned(), (*value).to_owned());
    }
    MailAccount::new(
        "acc-1",
        MailProvider::Imap,
        "me@example.com",
        config,
        "hunter2",
    )
}

fn source(server: &FakeImap) -> ImapSource {
    ImapSource::new(account(server, &[])).expect("source")
}

#[tokio::test]
async fn verify_reports_the_login_and_server_capabilities() {
    let server = FakeImap::start(FakePlan::with_folders(vec![folder("INBOX", None, 7)]));
    let outcome = source(&server).verify().await.expect("verify");
    assert!(
        outcome.detail.contains("已登录 me@example.com"),
        "{}",
        outcome.detail
    );
    let server_text = outcome.server.expect("server identity");
    for capability in ["IMAP4rev1", "IDLE", "MOVE", "UIDPLUS"] {
        assert!(server_text.contains(capability), "{server_text}");
    }
    assert!(!server.commands().is_empty());
}

#[tokio::test]
async fn folders_report_roles_unread_and_the_path_order() {
    let mut inbox = inbox_with(&["one", "two"]);
    inbox.messages[0].flags.push("\\Seen".to_owned());
    let mut sent = folder("Sent", Some("\\Sent"), 9);
    sent.push(message("sent one", ""), &["\\Seen"]);
    let mut trash = folder("Trash", Some("\\Trash"), 10);
    trash.push(message("gone", ""), &["\\Seen"]);
    let mut archive = folder("Archive", Some("\\Archive"), 11);
    archive.push(message("old", ""), &["\\Seen"]);
    let mut junk = folder("Junk", Some("\\Junk"), 12);
    junk.push(message("spam", ""), &["\\Seen"]);
    let projects = folder("Projects", None, 13);
    let server = FakeImap::start(FakePlan::with_folders(vec![
        inbox, sent, trash, archive, junk, projects,
    ]));

    let folders = source(&server).list_folders().await.expect("folders");
    let by_id: BTreeMap<&str, (crate::types::FolderRole, u32)> = folders
        .iter()
        .map(|folder| (folder.id.as_str(), (folder.role, folder.unread_count)))
        .collect();
    assert_eq!(by_id["INBOX"].0, crate::types::FolderRole::Inbox);
    assert_eq!(by_id["INBOX"].1, 1);
    assert_eq!(by_id["Sent"].0, crate::types::FolderRole::Sent);
    assert_eq!(by_id["Trash"].0, crate::types::FolderRole::Trash);
    assert_eq!(by_id["Archive"].0, crate::types::FolderRole::Archive);
    assert_eq!(by_id["Junk"].0, crate::types::FolderRole::Junk);
    assert_eq!(by_id["Projects"].0, crate::types::FolderRole::Other);
    let ids: Vec<&str> = folders.iter().map(|folder| folder.id.as_str()).collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted);
}

#[tokio::test]
async fn first_fetch_returns_every_message_and_a_uidvalidity_cursor() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one", "two"])]));
    let result = source(&server)
        .fetch(FetchOptions::default())
        .await
        .expect("fetch");
    assert_eq!(result.emails.len(), 2);
    assert_eq!(result.emails[0].uid, "1");
    assert_eq!(result.emails[1].uid, "2");
    assert_eq!(result.emails[1].message_id, "two@example.com");
    assert_eq!(result.cursor.as_ref().map(SyncCursor::as_str), Some("7:2"));
    assert!(!result.has_more);
    assert_eq!(result.received_at_by_uid.len(), 2);
    let arrival = result.received_at_by_uid["2"];
    assert_eq!(arrival.strftime("%Y-%m-%d").to_string(), "2026-11-12");
    let commands = server.commands();
    assert!(
        commands.iter().any(|line| line.contains("UID SEARCH ALL")),
        "{commands:?}"
    );
    assert!(
        commands.iter().any(|line| line.contains("BODY.PEEK[]")),
        "拉取必须使用 BODY.PEEK[]，不能设置 \\Seen：{commands:?}"
    );
}

#[tokio::test]
async fn incremental_fetch_returns_only_newer_mail() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one"])]));
    let first = source(&server)
        .fetch(FetchOptions::default())
        .await
        .expect("first fetch");
    server.push("INBOX", message("two", ""), &[]);
    let second = source(&server)
        .fetch(FetchOptions {
            since: first.cursor,
            ..FetchOptions::default()
        })
        .await
        .expect("second fetch");
    assert_eq!(second.emails.len(), 1);
    assert_eq!(second.emails[0].uid, "2");
    assert_eq!(second.cursor.as_ref().map(SyncCursor::as_str), Some("7:2"));
}

#[tokio::test]
async fn a_uidvalidity_change_restarts_the_cursor() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one", "two"])]));
    let first = source(&server)
        .fetch(FetchOptions::default())
        .await
        .expect("first fetch");
    server.set_uid_validity("INBOX", 8);
    let second = source(&server)
        .fetch(FetchOptions {
            since: first.cursor,
            ..FetchOptions::default()
        })
        .await
        .expect("second fetch");
    assert_eq!(
        second.emails.len(),
        2,
        "UIDVALIDITY 变了就必须重新同步，不能跳信"
    );
    assert_eq!(second.cursor.as_ref().map(SyncCursor::as_str), Some("8:2"));
}

#[tokio::test]
async fn the_limit_is_honest_and_has_more_drives_the_next_pass() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&[
        "one", "two", "three",
    ])]));
    let first = source(&server)
        .fetch(FetchOptions {
            limit: Some(2),
            ..FetchOptions::default()
        })
        .await
        .expect("first fetch");
    assert_eq!(first.emails.len(), 2);
    assert!(first.has_more);
    let second = source(&server)
        .fetch(FetchOptions {
            since: first.cursor,
            limit: Some(2),
            ..FetchOptions::default()
        })
        .await
        .expect("second fetch");
    assert_eq!(second.emails.len(), 1);
    assert!(!second.has_more);
    assert_eq!(second.emails[0].uid, "3");
}

#[tokio::test]
async fn fetch_folder_selects_the_named_mailbox() {
    let mut archive = folder("Archive", Some("\\Archive"), 11);
    archive.push(message("old", ""), &[]);
    let inbox = inbox_with(&["one"]);
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox, archive]));
    let result = source(&server)
        .fetch_folder("Archive", FetchOptions::default())
        .await
        .expect("fetch folder");
    assert_eq!(result.emails.len(), 1);
    assert!(
        server
            .commands()
            .iter()
            .any(|line| line.contains("SELECT") && line.contains("Archive"))
    );
}

#[tokio::test]
async fn get_message_reports_read_state_without_marking_seen() {
    let mut inbox = folder("INBOX", None, 7);
    inbox.push(message("unread", ""), &[]);
    inbox.push(message("read", ""), &["\\Seen"]);
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox]));

    let unread = source(&server)
        .get_message(MessageRef::in_folder("1", "INBOX"))
        .await
        .expect("message 1");
    assert!(!unread.is_read);
    assert_eq!(unread.folder_id.as_deref(), Some("INBOX"));
    assert_eq!(
        unread
            .received_at
            .map(|at| at.strftime("%Y-%m-%d").to_string()),
        Some("2026-11-12".to_owned())
    );
    assert!(unread.text.contains("body of unread"));

    let read = source(&server)
        .get_message(MessageRef::in_folder("2", "INBOX"))
        .await
        .expect("message 2");
    assert!(read.is_read);

    assert!(
        !server.commands().iter().any(|line| line.contains("STORE")),
        "读取邮件不得修改服务器旗标：{:?}",
        server.commands()
    );
}

#[tokio::test]
async fn attachment_bytes_are_decoded_from_the_fetched_message() {
    let with_attachment = "From: ann@example.com\r\n\
To: me@example.com\r\n\
Subject: with file\r\n\
Date: Tue, 10 Nov 2026 09:30:00 +0800\r\n\
Message-ID: <file@example.com>\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\
\r\n\
--b1\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
see attached\r\n\
--b1\r\n\
Content-Type: application/pdf; name=\"a.pdf\"\r\n\
Content-Disposition: attachment; filename=\"a.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
JVBERi0=\r\n\
--b1--\r\n";
    let mut inbox = folder("INBOX", None, 7);
    inbox.push(with_attachment.as_bytes().to_vec(), &[]);
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox]));

    let body = source(&server)
        .get_message(MessageRef::in_folder("1", "INBOX"))
        .await
        .expect("message");
    assert_eq!(body.attachments.len(), 1);
    assert_eq!(body.attachments[0].filename, "a.pdf");

    let data = source(&server)
        .get_attachment(MessageRef::in_folder("1", "INBOX"), "0")
        .await
        .expect("attachment");
    assert_eq!(data.info.filename, "a.pdf");
    assert_eq!(data.content, b"%PDF-".to_vec());
}

#[tokio::test]
async fn set_flags_adds_and_removes_seen_and_flagged() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one"])]));
    let reference = MessageRef::in_folder("1", "INBOX");
    source(&server)
        .set_flags(
            reference.clone(),
            MessageFlagsPatch {
                read: Some(true),
                flagged: Some(true),
            },
        )
        .await
        .expect("set flags");
    let flags = server.flags("INBOX", 1).expect("message");
    assert!(flags.iter().any(|flag| flag == "\\Seen"), "{flags:?}");
    assert!(flags.iter().any(|flag| flag == "\\Flagged"), "{flags:?}");

    source(&server)
        .set_flags(
            reference,
            MessageFlagsPatch {
                read: Some(false),
                flagged: None,
            },
        )
        .await
        .expect("clear seen");
    let flags = server.flags("INBOX", 1).expect("message");
    assert!(!flags.iter().any(|flag| flag == "\\Seen"), "{flags:?}");
}

#[tokio::test]
async fn move_uses_the_move_capability_when_the_server_has_it() {
    let mut target = folder("Archive", Some("\\Archive"), 11);
    target.push(message("placeholder", ""), &["\\Seen"]);
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one"]), target]));
    source(&server)
        .move_message(MessageRef::in_folder("1", "INBOX"), "Archive")
        .await
        .expect("move");
    assert_eq!(server.len("INBOX"), 0);
    assert_eq!(server.len("Archive"), 2, "占位件 + 移入件");
    assert!(
        server
            .commands()
            .iter()
            .any(|line| line.contains("UID MOVE"))
    );
}

#[tokio::test]
async fn advertised_move_rejection_is_protocol_failure_without_copy_fallback() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one"])]));
    let error = source(&server)
        .move_message(MessageRef::in_folder("1", "INBOX"), "Missing")
        .await
        .expect_err("advertised MOVE returned tagged NO");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(!error.retryable());
    assert_eq!(server.len("INBOX"), 1);
    let commands = server.commands();
    assert_eq!(
        commands
            .iter()
            .filter(|line| line.contains("UID MOVE"))
            .count(),
        1
    );
    assert!(!commands.iter().any(|line| line.contains("UID COPY")));
}

#[tokio::test]
async fn move_committed_before_connection_drop_is_never_replayed_by_adapter() {
    let server = FakeImap::start(FakePlan {
        lose_move_reply: true,
        ..FakePlan::with_folders(vec![
            inbox_with(&["one"]),
            folder("Archive", Some("\\Archive"), 11),
        ])
    });
    let adapter = ImapSource::new(account(&server, &[("retries", "2"), ("backoffMs", "10")]))
        .expect("adapter");
    let error = adapter
        .move_message(MessageRef::in_folder("1", "INBOX"), "Archive")
        .await
        .expect_err("provider committed MOVE without sending the tagged response");
    assert_eq!(error.code(), MailErrorCode::Network);
    assert!(!error.retryable());
    assert_eq!(server.len("INBOX"), 0);
    assert_eq!(server.len("Archive"), 1);
    let commands = server.commands();
    assert_eq!(
        commands
            .iter()
            .filter(|line| line.contains("UID MOVE"))
            .count(),
        1
    );
    assert!(!commands.iter().any(|line| line.contains("UID COPY")));
}

#[tokio::test]
async fn move_falls_back_to_copy_and_uid_expunge_without_move() {
    let mut plan = FakePlan::with_folders(vec![
        inbox_with(&["one"]),
        folder("Archive", Some("\\Archive"), 11),
    ]);
    plan.capabilities = vec!["IMAP4rev1", "UIDPLUS", "IDLE"];
    let server = FakeImap::start(plan);
    source(&server)
        .move_message(MessageRef::in_folder("1", "INBOX"), "Archive")
        .await
        .expect("move fallback");
    assert_eq!(server.len("INBOX"), 0);
    assert_eq!(server.len("Archive"), 1);
    let commands = server.commands();
    assert!(
        commands.iter().any(|line| line.contains("UID COPY")),
        "{commands:?}"
    );
    assert!(
        commands.iter().any(|line| line.contains("UID EXPUNGE")),
        "{commands:?}"
    );
}

#[tokio::test]
async fn delete_moves_to_trash_by_default() {
    let server = FakeImap::start(FakePlan::with_folders(vec![
        inbox_with(&["one"]),
        folder("Trash", Some("\\Trash"), 10),
    ]));
    source(&server)
        .delete(
            MessageRef::in_folder("1", "INBOX"),
            DeleteOptions::default(),
        )
        .await
        .expect("delete");
    assert_eq!(server.len("INBOX"), 0);
    assert_eq!(server.len("Trash"), 1);
}

#[tokio::test]
async fn permanent_delete_expunges_the_uid() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one", "two"])]));
    source(&server)
        .delete(
            MessageRef::in_folder("1", "INBOX"),
            DeleteOptions { permanent: true },
        )
        .await
        .expect("permanent delete");
    assert_eq!(server.len("INBOX"), 1);
    assert!(
        server
            .commands()
            .iter()
            .any(|line| line.contains("UID EXPUNGE"))
    );
}

#[tokio::test]
async fn search_returns_hits_from_the_server() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&[
        "quarterly report",
        "lunch",
    ])]));
    let hits = source(&server)
        .search(MailSearchQuery {
            subject: Some("report".to_owned()),
            ..MailSearchQuery::default()
        })
        .await
        .expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "1");
    assert_eq!(hits[0].folder_id.as_deref(), Some("INBOX"));
    assert!(
        server
            .commands()
            .iter()
            .any(|line| line.contains("UID SEARCH SUBJECT \"report\""))
    );
}

#[tokio::test]
async fn append_sent_writes_the_message_into_the_sent_folder() {
    let mut sent = folder("Sent", Some("\\Sent"), 9);
    sent.push(message("old", ""), &["\\Seen"]);
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one"]), sent]));
    let request = SendRequest {
        mime: message("outbound", ""),
        to: vec!["you@example.com".to_owned()],
        cc: Vec::new(),
        bcc: Vec::new(),
        from: "me@example.com".to_owned(),
        sent_folder_id: None,
    };
    let result = source(&server).append_sent(request).await.expect("append");
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(result.saved_to_sent(), crate::types::SentCopyState::Server);
    assert_eq!(server.len("Sent"), 2);
    assert!(
        server
            .commands()
            .iter()
            .any(|line| line.contains("APPEND \"Sent\"")),
        "{:?}",
        server.commands()
    );
}

#[tokio::test]
async fn watch_notifies_on_new_mail_and_stops() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.exists_on_idle = true;
    let server = FakeImap::start(plan);
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let callback: WatchCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let mut handle = source(&server)
        .watch(callback)
        .await
        .expect("watch")
        .expect("server supports IDLE");

    let deadline = Instant::now() + Duration::from_secs(5);
    while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(hits.load(Ordering::SeqCst) >= 1, "IDLE 没有触发回调");
    handle.stop();
    assert!(format!("{handle:?}").contains("active: false"));
}

#[tokio::test]
async fn supervised_watch_leaves_reconnect_to_the_service_after_disconnect() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.close_after_idle_continuation = true;
    let server = FakeImap::start(plan);
    let lost = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&lost);
    let handle = source(&server)
        .watch_supervised(Arc::new(|| {}), Arc::new(move || signal.notify_one()))
        .await
        .expect("start watch")
        .expect("fixture advertises IDLE");
    tokio::time::timeout(Duration::from_secs(3), lost.notified())
        .await
        .expect("connection loss is reported");
    handle.stop_and_wait().await;
    assert_eq!(
        server
            .commands()
            .iter()
            .filter(|command| command.ends_with(" IDLE"))
            .count(),
        1
    );
}

#[tokio::test]
async fn watch_is_none_without_the_idle_capability() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.capabilities = vec!["IMAP4rev1", "UIDPLUS"];
    let server = FakeImap::start(plan);
    let callback: WatchCallback = Arc::new(|| {});
    let result = source(&server).watch(callback).await.expect("watch");
    assert!(result.is_none(), "没有 IDLE 能力应返回 None，而不是报错");
}

#[tokio::test]
async fn a_rejected_login_is_auth_and_never_echoes_the_password() {
    let mut plan = FakePlan::with_folders(vec![folder("INBOX", None, 7)]);
    plan.password = "correct-horse".to_owned();
    plan.reject_login_detail = Some("bad credentials for hunter2".to_owned());
    let server = FakeImap::start(plan);
    let error = source(&server).verify().await.expect_err("login must fail");
    assert_eq!(error.code(), MailErrorCode::Auth);
    assert!(!error.message().contains("hunter2"), "{}", error.message());
    assert!(error.message().contains("***"), "{}", error.message());
    assert!(!error.retryable());
}

#[tokio::test]
async fn store_disconnect_before_acknowledgment_is_not_success_or_replayed() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.lose_store_reply = true;
    let server = FakeImap::start(plan);
    let source = ImapSource::new(account(&server, &[("retries", "2"), ("backoffMs", "10")]))
        .expect("source");
    let error = source
        .set_flags(
            MessageRef::in_folder("1", "INBOX"),
            MessageFlagsPatch {
                read: None,
                flagged: Some(true),
            },
        )
        .await
        .expect_err("no tagged OK");
    assert_eq!(error.code(), MailErrorCode::Network);
    assert!(!error.retryable());
    assert_eq!(
        server
            .commands()
            .iter()
            .filter(|line| line.contains(" UID STORE "))
            .count(),
        1
    );
    assert!(
        server
            .flags("INBOX", 1)
            .expect("message")
            .iter()
            .any(|flag| flag.eq_ignore_ascii_case("\\Flagged"))
    );
}

#[tokio::test]
async fn a_dropped_connection_is_retried_with_backoff() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.drop_connections = 1;
    let server = FakeImap::start(plan);
    let account = account(&server, &[("retries", "2"), ("backoffMs", "10")]);
    let source = ImapSource::new(account).expect("source");
    source.verify().await.expect("verify after retry");
    assert!(server.connections() >= 2, "第一条连接被丢弃后必须重连");
}

#[tokio::test]
async fn implicit_tls_is_verified_against_the_configured_ca() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.tls = Some(tls_server_config());
    let server = FakeImap::start(plan);
    let ca = write_ca("trusted", FIXTURE_CA_PEM);
    let account = account(
        &server,
        &[("tls", "true"), ("caFile", ca.to_str().expect("utf8 path"))],
    );
    let source = ImapSource::new(account).expect("source");
    let outcome = source.verify().await.expect("tls verify");
    assert!(
        outcome.detail.contains("implicit-tls"),
        "{}",
        outcome.detail
    );
}

#[tokio::test]
async fn tls_rejects_an_untrusted_ca() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.tls = Some(tls_server_config());
    let server = FakeImap::start(plan);
    let ca = write_ca("other", FIXTURE_OTHER_CA_PEM);
    let account = account(
        &server,
        &[("tls", "true"), ("caFile", ca.to_str().expect("utf8 path"))],
    );
    let source = ImapSource::new(account).expect("source");
    let error = source.verify().await.expect_err("wrong CA must fail");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(!error.retryable());
    assert!(error.message().contains("TLS"), "{}", error.message());
}

#[tokio::test]
async fn starttls_upgrades_the_connection_before_login() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.tls = Some(tls_server_config());
    plan.starttls = true;
    let server = FakeImap::start(plan);
    let ca = write_ca("starttls", FIXTURE_CA_PEM);
    let account = account(
        &server,
        &[
            ("tls", "true"),
            ("starttls", "true"),
            ("port", &server.port().to_string()),
            ("caFile", ca.to_str().expect("utf8 path")),
        ],
    );
    let source = ImapSource::new(account).expect("source");
    let outcome = source.verify().await.expect("starttls verify");
    assert!(outcome.detail.contains("starttls"), "{}", outcome.detail);
    let commands = server.commands();
    let starttls = commands
        .iter()
        .position(|line| line.contains("STARTTLS"))
        .expect("STARTTLS must be sent");
    let login = commands
        .iter()
        .position(|line| line.contains("LOGIN"))
        .expect("LOGIN must be sent");
    assert!(starttls < login, "STARTTLS 必须在 LOGIN 之前：{commands:?}");
}

#[tokio::test]
async fn folder_operations_create_rename_and_delete() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one"])]));
    let source = source(&server);

    source.create_folder("Projects").await.expect("create");
    assert!(
        server
            .commands()
            .iter()
            .any(|line| line.contains("CREATE") && line.contains("Projects"))
    );

    source
        .create_folder("Projects")
        .await
        .expect_err("duplicate create must fail");

    source
        .rename_folder("Projects", "Projects 2026")
        .await
        .expect("rename");
    assert!(
        server
            .commands()
            .iter()
            .any(|line| line.contains("RENAME") && line.contains("Projects"))
    );

    source.delete_folder("Projects 2026").await.expect("delete");
    assert!(
        server
            .commands()
            .iter()
            .any(|line| line.contains("DELETE") && line.contains("Projects 2026"))
    );
}

#[tokio::test]
async fn watch_over_starttls_negotiates_before_login() {
    let mut plan = FakePlan::with_folders(vec![inbox_with(&["one"])]);
    plan.tls = Some(tls_server_config());
    plan.starttls = true;
    plan.exists_on_idle = true;
    let server = FakeImap::start(plan);
    let ca = write_ca("watch-starttls", FIXTURE_CA_PEM);
    let account = account(
        &server,
        &[
            ("tls", "true"),
            ("starttls", "true"),
            ("port", &server.port().to_string()),
            ("caFile", ca.to_str().expect("utf8 path")),
        ],
    );
    let source = ImapSource::new(account).expect("source");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let callback: WatchCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let mut handle = source
        .watch(callback)
        .await
        .expect("watch")
        .expect("server supports IDLE");
    let deadline = Instant::now() + Duration::from_secs(5);
    while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(hits.load(Ordering::SeqCst) >= 1, "IDLE 没有触发回调");
    handle.stop();

    let commands = server.commands();
    let starttls: Vec<usize> = commands
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("STARTTLS"))
        .map(|(index, _)| index)
        .collect();
    let logins: Vec<usize> = commands
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("LOGIN"))
        .map(|(index, _)| index)
        .collect();
    assert!(
        starttls.len() >= 2 && logins.len() >= starttls.len(),
        "预检连接与 IDLE 连接都必须先 STARTTLS：{commands:?}"
    );
    for (index, starttls_at) in starttls.iter().enumerate() {
        assert!(
            *starttls_at < logins[index],
            "第 {} 条连接的 LOGIN 早于 STARTTLS：{commands:?}",
            index + 1
        );
    }
}

#[tokio::test]
async fn soft_delete_without_a_trash_folder_is_refused_not_expunged() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["keep me"])]));
    let error = source(&server)
        .delete(
            MessageRef::in_folder("1", "INBOX"),
            DeleteOptions::default(),
        )
        .await
        .expect_err("a server without Trash must not expunge");
    assert_eq!(error.code(), MailErrorCode::NotConfigured);
    assert!(
        error.message().contains("回收站") || error.message().contains("Trash"),
        "{}",
        error.message()
    );
    assert_eq!(server.len("INBOX"), 1, "邮件不能被静默永久删除");
    let flags = server.flags("INBOX", 1).expect("message");
    assert!(!flags.iter().any(|flag| flag == "\\Deleted"), "{flags:?}");

    // The explicit permanent path still works on the same server.
    source(&server)
        .delete(
            MessageRef::in_folder("1", "INBOX"),
            DeleteOptions { permanent: true },
        )
        .await
        .expect("permanent delete");
    assert_eq!(server.len("INBOX"), 0);
}

#[tokio::test]
async fn close_is_idempotent() {
    let server = FakeImap::start(FakePlan::with_folders(vec![folder("INBOX", None, 7)]));
    let source = source(&server);
    source.close().await.expect("close");
    source.close().await.expect("close again");
}

#[tokio::test]
async fn a_message_without_folder_scope_is_refused_for_mutations() {
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox_with(&["one"])]));
    let error = source(&server)
        .set_flags(
            MessageRef::new("1"),
            MessageFlagsPatch {
                read: Some(true),
                flagged: None,
            },
        )
        .await
        .expect_err("folder is required");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(error.message().contains("folder_id"), "{}", error.message());
}
