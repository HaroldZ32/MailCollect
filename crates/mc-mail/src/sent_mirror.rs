//! Local "Sent" mirror.
//!
//! The mirror is a protocol-neutral record builder plus an injected port: this
//! module never imports the store, so the server wires its own transaction and
//! `change_log` write behind [`SentMirrorPort`]. Tests use an in-memory fake.
//!
//! Dedupe key: `raw_email.uid = Message-ID` (a retried/replayed send writes one
//! row). A new local id defaults to `"<accountId>:sent:<uid>"`, distinct from the
//! received spelling `"<accountId>:<uid>"`. The store returns the actual row id.
//!
//! Bcc is deliberately absent: the mirror is a visible record, and blind
//! recipients must not leak into it. [`RawEmail`] has only `to`/`cc`.

use jiff::Timestamp;
use std::collections::BTreeMap;

use crate::errors::MailError;
use crate::types::RawEmail;

/// Longest `uid` accepted from a Message-ID before truncation.
pub const MAX_SENT_UID_CHARS: usize = 300;

/// Store-side writer for one mirrored message.
///
/// Implemented by the server over `mc-store`'s `upsert_emails` (insert OR IGNORE
/// on `(account_id, uid)`), returning whether a new row was inserted. The store
/// appends `change_log` in the same transaction; this port never sees a
/// connection.
pub trait SentMirrorPort: Send + Sync {
    /// Persist `email` with `proposed_id` as the candidate for a new row.
    /// An idempotent replay returns the existing row's ID with `inserted = false`.
    ///
    /// # Errors
    ///
    /// A typed [`MailError`] when the write fails; the dispatcher turns that
    /// into a user-visible warning and keeps the "already sent" fact.
    fn upsert_sent(
        &self,
        proposed_id: String,
        email: RawEmail,
    ) -> Result<SentMirrorRecord, MailError>;

    fn remember_protected(&self, _id: &str, _mime: &[u8]) -> Result<(), MailError> {
        Ok(())
    }
}

/// What the port wrote (or found already written).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentMirrorRecord {
    /// The record handed to the port.
    pub email: RawEmail,
    /// `false` = same `(account_id, uid)` already existed.
    pub inserted: bool,
    /// Actual local row ID returned by storage, including on deduplication.
    pub id: String,
}

/// Everything needed to build one local Sent record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentMirrorInput {
    pub account_id: String,
    pub from_name: Option<String>,
    pub from_email: String,
    /// Envelope To (never Bcc).
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    /// The text actually delivered (quoted original included by the composer).
    pub body_text: String,
    /// Client Message-ID; angle brackets optional.
    pub message_id: String,
    pub thread_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub has_attachments: bool,
    /// Defaults to the current time.
    pub sent_at: Option<Timestamp>,
    /// Defaults to `<accountId>:sent:<uid>`.
    pub id: Option<String>,
}

/// Normalise a Message-ID into the local `uid` spelling.
///
/// Trims, removes CR/LF, strips one pair of angle brackets, falls back to
/// `unknown-message-id` and truncates to [`MAX_SENT_UID_CHARS`] characters.
#[must_use]
pub fn sent_mirror_uid(message_id: &str) -> String {
    let cleaned = message_id
        .trim()
        .replace(['\r', '\n'], "")
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_owned();
    let uid = if cleaned.is_empty() {
        "unknown-message-id".to_owned()
    } else {
        cleaned
    };
    uid.chars().take(MAX_SENT_UID_CHARS).collect()
}

/// Build one [`RawEmail`] and hand it to the injected mirror port.
///
/// # Errors
///
/// Propagates the port's typed failure; nothing is sent to the network here.
pub fn mirror_sent_message(
    port: &dyn SentMirrorPort,
    input: SentMirrorInput,
) -> Result<SentMirrorRecord, MailError> {
    let uid = sent_mirror_uid(&input.message_id);
    let proposed_id = input
        .id
        .unwrap_or_else(|| format!("{}:sent:{uid}", input.account_id));
    let sent_at = input.sent_at.unwrap_or_else(Timestamp::now);

    let mut headers = BTreeMap::new();
    headers.insert("message-id".to_owned(), wrap_message_id(&uid));
    if let Some(in_reply_to) = input
        .in_reply_to
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        headers.insert("in-reply-to".to_owned(), wrap_message_id(in_reply_to));
    }
    let references: Vec<String> = input
        .references
        .iter()
        .map(|reference| wrap_message_id(reference.trim()))
        .filter(|reference| !reference.is_empty())
        .collect();
    if !references.is_empty() {
        headers.insert("references".to_owned(), references.join(" "));
    }

    let email = RawEmail {
        uid: uid.clone(),
        message_id: wrap_message_id(&uid),
        thread_id: input.thread_id,
        from_name: input.from_name,
        from_email: input.from_email,
        to: input.to,
        cc: input.cc,
        subject: input.subject,
        sent_at,
        body_text: input.body_text,
        has_attachments: input.has_attachments,
        headers,
    };
    port.upsert_sent(proposed_id, email)
}

/// Wrap a non-empty id in angle brackets exactly once.
#[must_use]
pub fn wrap_message_id(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return String::new();
    }
    if text.starts_with('<') && text.ends_with('>') {
        text.to_owned()
    } else {
        format!("<{}>", text.replace(['<', '>'], ""))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct FakePort {
        calls: Mutex<Vec<RawEmail>>,
        inserted: bool,
        fail: bool,
    }

    impl FakePort {
        fn new(inserted: bool) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                inserted,
                fail: false,
            }
        }
    }

    impl SentMirrorPort for FakePort {
        fn upsert_sent(
            &self,
            proposed_id: String,
            email: RawEmail,
        ) -> Result<SentMirrorRecord, MailError> {
            if self.fail {
                return Err(MailError::protocol("mirror write failed"));
            }
            self.calls.lock().expect("calls").push(email.clone());
            Ok(SentMirrorRecord {
                id: proposed_id,
                email,
                inserted: self.inserted,
            })
        }
    }

    fn input() -> SentMirrorInput {
        SentMirrorInput {
            account_id: "acc-1".to_owned(),
            from_name: Some("Ann".to_owned()),
            from_email: "ann@example.com".to_owned(),
            to: vec!["bob@example.com".to_owned()],
            cc: vec!["cc@example.com".to_owned()],
            subject: "Hello".to_owned(),
            body_text: "body".to_owned(),
            message_id: "m1@example.com".to_owned(),
            thread_id: Some("thread-1".to_owned()),
            in_reply_to: Some("parent@example.com".to_owned()),
            references: vec!["root@example.com".to_owned()],
            has_attachments: true,
            sent_at: Some(mc_shared::time::parse_instant("2026-11-12T03:04:05Z").expect("date")),
            id: None,
        }
    }

    #[test]
    fn builds_the_local_record_and_defaults_the_id() {
        let port = FakePort::new(true);
        let record = mirror_sent_message(&port, input()).expect("mirror");
        let email = &record.email;
        assert_eq!(record.id, "acc-1:sent:m1@example.com");
        assert_eq!(email.uid, "m1@example.com");
        assert_eq!(email.message_id, "<m1@example.com>");
        assert_eq!(email.from_email, "ann@example.com");
        assert_eq!(email.to, vec!["bob@example.com"]);
        assert_eq!(email.cc, vec!["cc@example.com"]);
        assert_eq!(email.subject, "Hello");
        assert_eq!(email.body_text, "body");
        assert_eq!(email.thread_id.as_deref(), Some("thread-1"));
        assert!(email.has_attachments);
        assert_eq!(email.sent_at.to_string(), "2026-11-12T03:04:05Z");
        assert_eq!(
            email.headers.get("message-id").map(String::as_str),
            Some("<m1@example.com>")
        );
        assert_eq!(
            email.headers.get("in-reply-to").map(String::as_str),
            Some("<parent@example.com>")
        );
        assert_eq!(
            email.headers.get("references").map(String::as_str),
            Some("<root@example.com>")
        );
        // The store port received exactly the record that was returned.
        assert_eq!(port.calls.lock().expect("calls").len(), 1);
    }

    #[test]
    fn replayed_message_reports_not_inserted() {
        let port = FakePort::new(false);
        let record = mirror_sent_message(&port, input()).expect("mirror");
        assert!(!record.inserted);
    }

    #[test]
    fn mirror_failure_is_typed() {
        let port = FakePort {
            calls: Mutex::new(Vec::new()),
            inserted: true,
            fail: true,
        };
        let error = mirror_sent_message(&port, input()).expect_err("mirror failed");
        assert_eq!(error.message(), "mirror write failed");
    }

    #[test]
    fn uid_normalisation_handles_brackets_newlines_and_garbage() {
        assert_eq!(sent_mirror_uid("<abc@example.com>"), "abc@example.com");
        assert_eq!(sent_mirror_uid(" <abc@example.com>\r\n"), "abc@example.com");
        assert_eq!(sent_mirror_uid("   "), "unknown-message-id");
        let long = "x".repeat(MAX_SENT_UID_CHARS + 10);
        assert_eq!(sent_mirror_uid(&long).chars().count(), MAX_SENT_UID_CHARS);
    }

    #[test]
    fn explicit_id_wins_and_wrapping_is_idempotent() {
        let port = FakePort::new(true);
        let mut input = input();
        input.id = Some("custom-id".to_owned());
        input.message_id = "<already@example.com>".to_owned();
        let record = mirror_sent_message(&port, input).expect("mirror");
        assert_eq!(record.id, "custom-id");
        assert_eq!(record.email.uid, "already@example.com");
        assert_eq!(record.email.message_id, "<already@example.com>");
    }
}
