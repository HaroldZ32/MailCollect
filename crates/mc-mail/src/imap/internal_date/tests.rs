use std::collections::BTreeMap;

use super::*;
use crate::account::MailAccount;
use crate::imap::ImapSource;
use crate::imap::fake::{FakeFolder, FakeImap, FakePlan};
use crate::types::{FetchOptions, MailProvider, MailSource, MessageRef};

#[test]
fn imap_internal_date_parses_spaces_offsets_and_fractional_seconds() {
    for (input, expected) in [
        (" 7-Nov-2026 01:02:03 +0530", "2026-11-06T19:32:03Z"),
        (
            "07-Nov-2026 01:02:03.012345678 -0330",
            "2026-11-07T04:32:03.012345678Z",
        ),
        ("31-Dec-1969 23:59:59.8 +0000", "1969-12-31T23:59:59.8Z"),
    ] {
        assert_eq!(
            parse(input),
            Some(expected.parse().expect("expected instant"))
        );
    }
    for invalid in [
        "31-Feb-2026 01:02:03 +0000",
        "07-Nov-2026 01:02:03",
        "07-Nov-2026 01:02:03 +0760",
        "07-Nov-2026 01:02:03 +0000 trailing",
    ] {
        assert!(parse(invalid).is_none(), "invalid INTERNALDATE accepted");
    }
}

#[tokio::test]
async fn imap_internal_date_survives_fetch_and_reader_without_replacing_sender_date() {
    let mut inbox = FakeFolder::new("INBOX", None, 7);
    let mime = b"From: sender@example.test\r\nDate: Thu, 5 Nov 2026 11:00:00 +0800\r\nSubject: Date fixture\r\n\r\nStatus update\r\n";
    inbox.push(mime, &[]);
    inbox.messages[0].internal_date = " 7-Nov-2026 01:02:03.012345678 -0330".to_owned();
    inbox.push(mime, &[]);
    inbox.messages[1].internal_date = "31-Feb-2026 01:02:03 +0000".to_owned();
    let server = FakeImap::start(FakePlan::with_folders(vec![inbox]));
    let account = MailAccount::new(
        "fixture",
        MailProvider::Imap,
        "me@example.com",
        BTreeMap::from([
            ("host".to_owned(), "127.0.0.1".to_owned()),
            ("port".to_owned(), server.port().to_string()),
            ("tls".to_owned(), "false".to_owned()),
            ("retries".to_owned(), "0".to_owned()),
        ]),
        "hunter2",
    );
    let source = ImapSource::new(account).expect("fixture source");
    let page = source
        .fetch(FetchOptions::default())
        .await
        .expect("IMAP sync fetch");
    assert_eq!(page.emails.len(), 2);
    assert_eq!(page.emails[0].sent_at.to_string(), "2026-11-05T03:00:00Z");
    assert_eq!(
        page.received_at_by_uid["1"].to_string(),
        "2026-11-07T04:32:03.012345678Z"
    );
    assert!(!page.received_at_by_uid.contains_key("2"));
    let body = source
        .get_message(MessageRef::in_folder("1", "INBOX"))
        .await
        .expect("IMAP reader fetch");
    assert_eq!(body.received_at, Some(page.received_at_by_uid["1"]));
    assert_eq!(body.sent_at, page.emails[0].sent_at);
    assert!(body.text.contains("Status update"));
}
