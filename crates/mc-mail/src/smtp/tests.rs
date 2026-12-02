//! End-to-end SMTP client tests against the scripted fake server.

use std::collections::BTreeMap;
use std::net::TcpListener;

use crate::account::MailAccount;
use crate::errors::MailErrorCode;
use crate::types::MailProvider;

use super::fake::{Behaviour, Fixture, Mode, test_ca_file};
use super::{SmtpClient, SmtpEnvelope};

fn account(port: u16, secure: bool, extra: &[(&str, &str)]) -> MailAccount {
    let mut config = BTreeMap::new();
    config.insert("smtpHost".to_owned(), "localhost".to_owned());
    config.insert("smtpPort".to_owned(), port.to_string());
    config.insert("smtpSecure".to_owned(), secure.to_string());
    config.insert("caFile".to_owned(), test_ca_file().display().to_string());
    for (key, value) in extra {
        config.insert((*key).to_owned(), (*value).to_owned());
    }
    MailAccount::new(
        "acc-1",
        MailProvider::Imap,
        "user@example.com",
        config,
        "hunter2",
    )
}

fn client(port: u16, secure: bool, extra: &[(&str, &str)]) -> SmtpClient {
    SmtpClient::from_account(&account(port, secure, extra)).expect("client builds")
}

fn envelope(recipients: &[&str]) -> SmtpEnvelope {
    SmtpEnvelope {
        from: "user@example.com".to_owned(),
        recipients: recipients.iter().map(|value| (*value).to_owned()).collect(),
        message: b"Subject: hi\r\n\r\nHello\r\n.hidden line\r\n".to_vec(),
    }
}

#[test]
fn implicit_tls_submission_is_delivered() {
    let fixture = Fixture::start(Behaviour::default());
    let client = client(fixture.port(), true, &[]);

    let receipt = client
        .submit(&envelope(&["ann@example.com", "bob@example.com"]))
        .expect("submit over implicit TLS");

    assert_eq!(
        receipt.accepted,
        vec!["ann@example.com".to_owned(), "bob@example.com".to_owned()]
    );
    assert!(receipt.rejected.is_empty());
    assert!(
        receipt.response.contains("queued as fake-1"),
        "unexpected response: {}",
        receipt.response
    );

    let captured = fixture.captured_messages();
    assert_eq!(captured.len(), 1);
    let message = String::from_utf8_lossy(&captured[0]);
    assert!(message.contains("Subject: hi"));
    assert!(message.contains("Hello"));
    assert!(
        message.contains(".hidden line"),
        "dot-stuffed line must arrive intact: {message}"
    );
    assert_eq!(fixture.used_mechanisms(), vec!["PLAIN".to_owned()]);
}

#[test]
fn starttls_is_negotiated_and_login_is_used_when_plain_is_absent() {
    let fixture = Fixture::start(Behaviour {
        mode: Mode::StartTls,
        auth_mechanisms: vec!["LOGIN"],
        ..Behaviour::default()
    });
    let client = client(fixture.port(), false, &[]);

    let receipt = client
        .submit(&envelope(&["ann@example.com"]))
        .expect("submit");
    assert_eq!(receipt.accepted, vec!["ann@example.com".to_owned()]);
    assert_eq!(fixture.used_mechanisms(), vec!["LOGIN".to_owned()]);
    assert_eq!(fixture.captured_messages().len(), 1);
}

#[test]
fn starttls_is_required_when_the_server_does_not_offer_it() {
    let fixture = Fixture::start(Behaviour {
        mode: Mode::StartTls,
        offer_starttls: false,
        ..Behaviour::default()
    });
    let client = client(fixture.port(), false, &[]);

    let error = client
        .submit(&envelope(&["ann@example.com"]))
        .expect_err("no plaintext downgrade");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(error.message().contains("STARTTLS"), "{}", error.message());
    assert!(fixture.captured_messages().is_empty());
}

#[test]
fn rejected_credentials_are_typed_and_the_password_is_redacted() {
    let fixture = Fixture::start(Behaviour {
        password: "server-side-password".to_owned(),
        echo_password_on_auth_failure: true,
        ..Behaviour::default()
    });
    let client = client(fixture.port(), true, &[]);

    let error = client
        .submit(&envelope(&["ann@example.com"]))
        .expect_err("credentials rejected");
    assert_eq!(error.code(), MailErrorCode::Auth);
    assert!(!error.retryable());
    assert!(
        !error.message().contains("hunter2"),
        "the password leaked: {}",
        error.message()
    );
    assert!(fixture.captured_messages().is_empty());
}

#[test]
fn a_partially_rejected_recipient_is_reported_without_failing_the_send() {
    let fixture = Fixture::start(Behaviour {
        reject_recipients: vec![("bob@example.com".to_owned(), 550)],
        ..Behaviour::default()
    });
    let client = client(fixture.port(), true, &[]);

    let receipt = client
        .submit(&envelope(&["ann@example.com", "bob@example.com"]))
        .expect("at least one recipient accepted");

    assert_eq!(receipt.accepted, vec!["ann@example.com".to_owned()]);
    assert_eq!(receipt.rejected.len(), 1);
    assert_eq!(receipt.rejected[0].recipient, "bob@example.com");
    assert_eq!(receipt.rejected[0].code, 550);
    assert_eq!(fixture.captured_messages().len(), 1);
}

#[test]
fn all_recipients_rejected_sends_no_data() {
    let fixture = Fixture::start(Behaviour {
        reject_recipients: vec![("ann@example.com".to_owned(), 550)],
        ..Behaviour::default()
    });
    let client = client(fixture.port(), true, &[]);

    let error = client
        .submit(&envelope(&["ann@example.com"]))
        .expect_err("nothing accepted");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(!error.retryable());
    assert!(fixture.captured_messages().is_empty());
}

#[test]
fn a_silent_server_times_out_as_a_retryable_network_error() {
    let fixture = Fixture::start(Behaviour {
        mode: Mode::Silent,
        ..Behaviour::default()
    });
    let client = client(fixture.port(), true, &[("timeoutMs", "300")]);

    let error = client
        .submit(&envelope(&["ann@example.com"]))
        .expect_err("greeting never arrives");
    assert_eq!(error.code(), MailErrorCode::Network);
    assert!(error.retryable());
    assert!(
        error.message().contains("超时"),
        "unexpected message: {}",
        error.message()
    );
}

#[test]
fn a_refused_connection_is_a_retryable_network_error() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind temporary listener");
    let port = listener.local_addr().expect("address").port();
    drop(listener);

    let client = client(port, true, &[]);
    let error = client
        .submit(&envelope(&["ann@example.com"]))
        .expect_err("connection refused");
    assert_eq!(error.code(), MailErrorCode::Network);
    assert!(error.retryable());
}

#[test]
fn a_rejected_mail_from_is_a_protocol_error() {
    let fixture = Fixture::start(Behaviour {
        fail_mail_from: Some(554),
        ..Behaviour::default()
    });
    let client = client(fixture.port(), true, &[]);

    let error = client
        .submit(&envelope(&["ann@example.com"]))
        .expect_err("MAIL FROM refused");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(!error.retryable());
    assert!(fixture.captured_messages().is_empty());
}

#[test]
fn a_temporary_final_data_rejection_can_retry_to_one_delivery() {
    let fixture = Fixture::start(Behaviour {
        final_data_failures: [451].into(),
        ..Behaviour::default()
    });
    let client = client(fixture.port(), true, &[]);
    let message = envelope(&["ann@example.com"]);

    let error = client.submit(&message).expect_err("DATA must be rejected");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(error.retryable(), "SMTP 451 must be retryable: {error}");
    assert!(error.message().contains("451"));
    assert!(!error.message().contains("hunter2"));
    assert!(fixture.captured_messages().is_empty());

    client.submit(&message).expect("retry accepted");
    assert_eq!(fixture.captured_messages().len(), 1);
}

#[test]
fn a_permanent_final_data_rejection_stays_nonretryable() {
    let fixture = Fixture::start(Behaviour {
        final_data_failures: [550].into(),
        ..Behaviour::default()
    });
    let error = client(fixture.port(), true, &[])
        .submit(&envelope(&["ann@example.com"]))
        .expect_err("DATA must be rejected");
    assert!(!error.retryable());
    assert!(error.message().contains("550"));
    assert!(!error.message().contains("hunter2"));
    assert!(fixture.captured_messages().is_empty());
}

#[test]
fn a_temporary_mail_or_auth_reply_is_retryable_before_data() {
    for (behaviour, code) in [
        (
            Behaviour {
                fail_mail_from: Some(452),
                ..Behaviour::default()
            },
            "452",
        ),
        (
            Behaviour {
                fail_auth: Some(454),
                ..Behaviour::default()
            },
            "454",
        ),
        (
            Behaviour {
                fail_auth: Some(454),
                auth_mechanisms: vec!["LOGIN"],
                ..Behaviour::default()
            },
            "454",
        ),
    ] {
        let fixture = Fixture::start(behaviour);
        let error = client(fixture.port(), true, &[])
            .submit(&envelope(&["ann@example.com"]))
            .expect_err("submission must stop before DATA");
        assert!(error.retryable(), "SMTP {code} must be retryable: {error}");
        assert!(error.message().contains(code));
        assert!(!error.message().contains("hunter2"));
        assert!(fixture.captured_messages().is_empty());
    }
}

#[test]
fn recipient_failures_retry_only_if_no_recipient_received_the_message() {
    let fixture = Fixture::start(Behaviour {
        reject_recipients: vec![
            ("hard@example.com".into(), 550),
            ("soft@example.com".into(), 450),
        ],
        ..Behaviour::default()
    });
    let client = client(fixture.port(), true, &[]);
    let none = client
        .submit(&envelope(&["hard@example.com", "soft@example.com"]))
        .expect_err("all recipients rejected");
    assert!(none.retryable(), "one recipient can be retried: {none}");
    assert!(none.message().contains("450"));
    assert!(fixture.captured_messages().is_empty());

    let partial = client
        .submit(&envelope(&["ok@example.com", "soft@example.com"]))
        .expect("accepted recipients are delivered once");
    assert_eq!(partial.accepted, ["ok@example.com"]);
    assert_eq!(partial.rejected[0].code, 450);
    assert_eq!(fixture.captured_messages().len(), 1);
}

#[test]
fn verify_authenticates_without_sending_mail() {
    let fixture = Fixture::start(Behaviour::default());
    let client = client(fixture.port(), true, &[]);

    client.verify().expect("verification succeeds");
    assert!(fixture.captured_messages().is_empty());
    assert_eq!(fixture.used_mechanisms(), vec!["PLAIN".to_owned()]);
}

#[test]
fn oauth2_accounts_are_refused_before_any_connection() {
    let error = SmtpClient::from_account(&account(465, true, &[("authMode", "oauth2")]))
        .expect_err("XOAUTH2 is an extension point");
    assert_eq!(error.code(), MailErrorCode::Unsupported);
    assert!(!error.message().contains("hunter2"));
}
