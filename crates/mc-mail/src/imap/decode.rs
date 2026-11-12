//! MIME → [`RawEmail`] / [`MessageBody`] for one message retrieved with
//! `UID FETCH … BODY.PEEK[]`.
//!
//! Parsing itself belongs to [`crate::mime`], the crate's single parse
//! boundary; this module only applies the IMAP rules:
//!
//! - **Server arrival time.** `INTERNALDATE` is the server-recorded arrival
//!   time and is reported both in [`RawEmail`] consumers (`received_at_by_uid`)
//!   and on [`MessageBody::received_at`]; it is never substituted for the
//!   sender's `Date`.
//! - **Read state.** `is_read` comes from the `\Seen` flag of the same fetch,
//!   so the reader pane and the list agree without a second round trip. The
//!   fetch itself uses `BODY.PEEK[]`, so reading a message never marks it read;
//!   only [`crate::MailSource::set_flags`] changes the server flag.
//! - **Stable keys.** A missing `Message-ID` becomes the account-wide fallback
//!   `<account.uid@mailcollect.local>`.
//!
//! Quoted history and signatures are *not* stripped here (that is
//! `mc-pipeline`'s job); only the allow-listed headers survive the shared
//! parser.

use chrono::{DateTime, FixedOffset, Utc};

use crate::errors::MailError;
use crate::mime::{ParsedAttachment, ParsedMessage, parse_message, stable_message_id};
use crate::types::{AttachmentData, AttachmentInfo, MessageBody, RawEmail};

/// Decode one fetched message into a [`RawEmail`].
pub(crate) fn raw_email(
    account_id: &str,
    uid: u32,
    raw: &[u8],
    internal_date: Option<DateTime<FixedOffset>>,
) -> Result<RawEmail, MailError> {
    let key = uid.to_string();
    let parsed = parse(raw, &key)?;
    let sent_at = sent_at(&parsed, internal_date);
    Ok(RawEmail {
        uid: key,
        message_id: parsed
            .message_id()
            .map(str::to_owned)
            .unwrap_or_else(|| stable_message_id(account_id, &parsed_key(uid))),
        thread_id: parsed.refs.parent_id().map(str::to_owned),
        from_name: parsed.from_name.clone(),
        from_email: parsed.from_email.clone(),
        to: parsed.to.clone(),
        cc: parsed.cc.clone(),
        subject: parsed.subject.clone(),
        sent_at,
        body_text: parsed.text.clone(),
        has_attachments: parsed.has_attachments(),
        headers: parsed.headers.clone(),
    })
}

/// Decode one fetched message into a [`MessageBody`] for the reader pane.
///
/// `html` is returned **unsanitised**: the API boundary sanitises once, as the
/// type's contract states.
pub(crate) fn message_body(
    uid: u32,
    folder_id: &str,
    raw: &[u8],
    internal_date: Option<DateTime<FixedOffset>>,
    is_read: bool,
) -> Result<MessageBody, MailError> {
    let key = uid.to_string();
    let parsed = parse(raw, &key)?;
    let sent_at = sent_at(&parsed, internal_date);
    let attachments = parsed
        .attachments
        .iter()
        .enumerate()
        .map(|(index, attachment)| attachment_info(index, attachment))
        .collect();
    Ok(MessageBody {
        id: key,
        folder_id: Some(folder_id.to_owned()),
        subject: parsed.subject,
        from_name: parsed.from_name,
        from_email: parsed.from_email,
        to: parsed.to,
        cc: parsed.cc,
        sent_at,
        received_at: internal_date,
        is_read,
        attachments,
        text: parsed.text,
        html: parsed.html,
    })
}

/// Decode exactly one attachment part.
///
/// `attachment_id` is the decimal position in the list [`message_body`]
/// reported, which is what the reader pane hands back.
pub(crate) fn attachment_at(
    uid: u32,
    folder_id: &str,
    raw: &[u8],
    attachment_id: &str,
) -> Result<AttachmentData, MailError> {
    let index = attachment_index(attachment_id)?;
    let parsed = parse(raw, &uid.to_string())?;
    let attachment = parsed.attachments.get(index).ok_or_else(|| {
        MailError::protocol(format!(
            "【IMAP 取附件】这封邮件（UID {uid}，{folder_id}）没有序号 {index} 的附件"
        ))
    })?;
    Ok(AttachmentData {
        info: attachment_info(index, attachment),
        content: attachment.data.clone(),
    })
}

/// Whether a fetched flag list marks the message read.
#[must_use]
pub(crate) fn is_read(flag: async_imap::types::Flag<'_>) -> bool {
    matches!(flag, async_imap::types::Flag::Seen)
}

/// Decimal position parser shared by the attachment path.
pub(crate) fn attachment_index(raw: &str) -> Result<usize, MailError> {
    raw.trim()
        .parse::<usize>()
        .map_err(|_| MailError::protocol(format!("【IMAP 取附件】附件序号不是非负整数：{raw:?}")))
}

fn attachment_info(index: usize, attachment: &ParsedAttachment) -> AttachmentInfo {
    AttachmentInfo {
        id: index.to_string(),
        filename: attachment.filename.clone(),
        mime_type: attachment.mime_type.clone(),
        size: attachment.size,
        inline: attachment.inline,
    }
}

/// Run the shared parser, naming the UID in the failure.
fn parse(raw: &[u8], uid: &str) -> Result<ParsedMessage, MailError> {
    parse_message(raw).map_err(|error| {
        MailError::protocol(format!(
            "IMAP 解析邮件（UID {uid}，{} 字节）：{}",
            raw.len(),
            error.message()
        ))
    })
}

/// `Date:` as an absolute instant; the server timestamp is the fallback when
/// the header is missing or unusable.
fn sent_at(
    parsed: &ParsedMessage,
    internal_date: Option<DateTime<FixedOffset>>,
) -> DateTime<FixedOffset> {
    parsed
        .date
        .map(|date| date.fixed_offset())
        .or(internal_date)
        .unwrap_or_else(|| Utc::now().fixed_offset())
}

/// The stable fallback key for a UID (no folder: a UID is mailbox-scoped, and
/// the store keys on `(account, message-id)` after this fallback).
fn parsed_key(uid: u32) -> String {
    format!("uid-{uid}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSAGE: &[u8] = b"From: \"Ann Lee\" <ann@example.com>\r\n\
To: me@example.com\r\n\
Subject: hello\r\n\
Date: Tue, 10 Nov 2026 09:30:00 +0800\r\n\
Message-ID: <hello@example.com>\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
hello there\r\n";

    fn arrival() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-11-11T08:00:00+08:00").expect("date")
    }

    #[test]
    fn raw_email_uses_the_shared_parser_and_the_arrival_time() {
        let email = raw_email("acc-1", 7, MESSAGE, Some(arrival())).expect("decode");
        assert_eq!(email.uid, "7");
        assert_eq!(email.message_id, "hello@example.com");
        assert_eq!(email.subject, "hello");
        assert_eq!(email.from_name.as_deref(), Some("Ann Lee"));
        assert_eq!(email.from_email, "ann@example.com");
        assert_eq!(
            email.sent_at,
            DateTime::parse_from_rfc3339("2026-11-10T09:30:00+08:00").expect("date")
        );
        assert!(email.body_text.contains("hello there"));
        assert!(!email.has_attachments);
    }

    #[test]
    fn a_missing_message_id_falls_back_to_the_uid() {
        let no_id = b"From: a@example.com\r\nSubject: x\r\n\r\nbody\r\n";
        let email = raw_email("acc-1", 9, no_id, None).expect("decode");
        assert!(email.message_id.contains("uid-9"), "{}", email.message_id);
    }

    #[test]
    fn message_body_reports_folder_arrival_and_read_state() {
        let body = message_body(7, "INBOX", MESSAGE, Some(arrival()), true).expect("body");
        assert_eq!(body.id, "7");
        assert_eq!(body.folder_id.as_deref(), Some("INBOX"));
        assert_eq!(body.received_at, Some(arrival()));
        assert!(body.is_read);
        assert!(body.text.contains("hello there"));
    }

    #[test]
    fn a_missing_date_header_falls_back_to_the_arrival_time() {
        let no_date = b"From: a@example.com\r\nSubject: x\r\n\r\nbody\r\n";
        let body = message_body(1, "INBOX", no_date, Some(arrival()), false).expect("body");
        assert_eq!(body.sent_at, arrival());
    }

    #[test]
    fn unparsable_payloads_are_typed_protocol_errors_naming_the_uid() {
        let error = raw_email("acc-1", 12, b"nohdr\r\n", None).expect_err("not a message");
        assert_eq!(error.code(), crate::errors::MailErrorCode::Protocol);
        assert!(error.message().contains("12"), "{}", error.message());
    }

    #[test]
    fn attachment_index_errors_are_typed() {
        for bad in ["", "x", "-1", "1.5"] {
            let error = attachment_index(bad).expect_err("bad id");
            assert_eq!(
                error.code(),
                crate::errors::MailErrorCode::Protocol,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn out_of_range_attachment_names_the_uid() {
        let error = attachment_at(7, "INBOX", MESSAGE, "3").expect_err("no attachment");
        assert!(error.message().contains("UID 7"), "{}", error.message());
    }
}
