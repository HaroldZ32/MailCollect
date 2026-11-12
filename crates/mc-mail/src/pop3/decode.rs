//! MIME → [`RawEmail`] / [`MessageBody`] for one message retrieved with `RETR`.
//!
//! Parsing itself belongs to [`crate::mime`], the crate's single parse
//! boundary; this module only applies the POP3 rules:
//!
//! - **No arrival time.** POP3 never reports a server arrival time, so
//!   [`crate::types::FetchResult::received_at_by_uid`] stays empty and
//!   `received_at` is `None`; `sent_at` comes from the `Date` header and is
//!   "now" only when that header is missing or unusable.
//! - **No read state.** `is_read` is always `false`: POP3 has no server-side
//!   flag, and read state is a local store decision.
//! - **No eager attachment decoding.** [`raw_email`] only reports whether
//!   attachments exist; [`attachment_at`] decodes exactly the one part the
//!   caller asked for.
//! - **Stable keys.** A missing `Message-ID` becomes the account-wide fallback
//!   `<account.uidl@mailcollect.local>`, so dedupe and threading keys are never
//!   empty.
//! - **v1.1 thread hint.** `thread_id` is `In-Reply-To`, else the FIRST
//!   `References` entry (`threadHint` in the behaviour reference), not the
//!   shared `ThreadRefs::parent_id()` (which prefers the newest ancestor).
//!   Changing it would re-key threads for accounts synced by v1.1.
//! - **`has_attachments` ignores inline parts.** An inline `cid:` image is body
//!   content, not a file the reader must offer for download (the shared
//!   parser's rule).
//!
//! Quoted history and signatures are *not* stripped here (that is
//! `mc-pipeline`'s job); only the nine allow-listed headers survive the shared
//! parser, so an unfiltered header block never reaches storage or a model.

use chrono::{DateTime, FixedOffset, Utc};

use crate::errors::MailError;
use crate::mime::{ParsedAttachment, ParsedMessage, parse_message, stable_message_id};
use crate::types::{AttachmentData, AttachmentInfo, MessageBody, RawEmail};

/// Convert one retrieved message into a [`RawEmail`].
///
/// # Errors
///
/// [`crate::errors::MailErrorCode::Protocol`] when the bytes are not a message
/// at all. The caller burns the UIDL into the cursor and continues, so one
/// damaged message cannot wedge the account.
pub(crate) fn raw_email(account_id: &str, uidl: &str, raw: &[u8]) -> Result<RawEmail, MailError> {
    let parsed = parse(raw, uidl)?;
    Ok(RawEmail {
        uid: uidl.to_owned(),
        message_id: parsed
            .message_id()
            .map(str::to_owned)
            .unwrap_or_else(|| stable_message_id(account_id, uidl)),
        thread_id: thread_hint(&parsed),
        from_name: parsed.from_name.clone(),
        from_email: parsed.from_email.clone(),
        to: parsed.to.clone(),
        cc: parsed.cc.clone(),
        subject: parsed.subject.clone(),
        sent_at: sent_at(&parsed),
        body_text: parsed.text.clone(),
        has_attachments: parsed.has_attachments(),
        headers: parsed.headers.clone(),
    })
}

/// Convert one retrieved message into a [`MessageBody`] for the reader pane.
///
/// `html` is returned **unsanitised**: the API boundary sanitises once, as the
/// type's contract states.
pub(crate) fn message_body(uidl: &str, raw: &[u8]) -> Result<MessageBody, MailError> {
    let parsed = parse(raw, uidl)?;
    let sent_at = sent_at(&parsed);
    let attachments = parsed
        .attachments
        .iter()
        .enumerate()
        .map(|(index, attachment)| attachment_info(index, attachment))
        .collect();
    Ok(MessageBody {
        id: uidl.to_owned(),
        // POP3 has no folder scope; the message lives in the one mailbox.
        folder_id: None,
        subject: parsed.subject,
        from_name: parsed.from_name,
        from_email: parsed.from_email,
        to: parsed.to,
        cc: parsed.cc,
        sent_at,
        // POP3 never reports an arrival time.
        received_at: None,
        // POP3 has no server read flag; read state is local.
        is_read: false,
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
    uidl: &str,
    raw: &[u8],
    attachment_id: &str,
) -> Result<AttachmentData, MailError> {
    let index = attachment_index(attachment_id)?;
    let parsed = parse(raw, uidl)?;
    let attachment = parsed.attachments.get(index).ok_or_else(|| {
        MailError::protocol(format!("【POP3 取附件】这封邮件没有序号 {index} 的附件"))
    })?;
    Ok(AttachmentData {
        info: attachment_info(index, attachment),
        content: attachment.data.clone(),
    })
}

/// Run the shared parser, naming the UIDL in the failure.
fn parse(raw: &[u8], uidl: &str) -> Result<ParsedMessage, MailError> {
    parse_message(raw).map_err(|error| {
        MailError::protocol(format!(
            "POP3 解析邮件（UIDL {uidl}，{} 字节）：{}",
            raw.len(),
            error.message()
        ))
    })
}

/// The v1.1 reply hint: `In-Reply-To`, else the FIRST `References` entry.
fn thread_hint(parsed: &ParsedMessage) -> Option<String> {
    parsed
        .refs
        .in_reply_to
        .first()
        .or_else(|| parsed.refs.references.first())
        .cloned()
}

/// `Date:` as an absolute instant.
///
/// The shared parser normalises the header to UTC: the instant is preserved,
/// the sender's offset is not. Every adapter inherits that spelling, so one
/// message read through IMAP and through POP3 compares equal.
fn sent_at(parsed: &ParsedMessage) -> DateTime<FixedOffset> {
    parsed
        .date
        .map(|date| date.fixed_offset())
        .unwrap_or_else(|| Utc::now().fixed_offset())
}

/// Attachment metadata for one parsed part; the id is its position in the list.
fn attachment_info(index: usize, attachment: &ParsedAttachment) -> AttachmentInfo {
    AttachmentInfo {
        id: index.to_string(),
        filename: attachment.filename.clone(),
        mime_type: attachment.mime_type.clone(),
        size: attachment.size,
        inline: attachment.inline,
    }
}

/// Parse the reader pane's attachment id (a decimal position).
fn attachment_index(attachment_id: &str) -> Result<usize, MailError> {
    attachment_id.trim().parse::<usize>().map_err(|_| {
        MailError::protocol(format!(
            "【POP3 取附件】附件 id 必须是序号，收到 {attachment_id:?}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::MailErrorCode;

    const PLAIN: &[u8] = b"From: \"Ann Lee\" <ann@example.com>\r\n\
To: me@example.com, Bob <bob@example.com>\r\n\
Cc: carol@example.com\r\n\
Subject: Quarterly plan\r\n\
Date: Tue, 10 Nov 2026 09:30:00 +0800\r\n\
Message-ID: <m1@example.com>\r\n\
In-Reply-To: <parent@example.com>\r\n\
References: <root@example.com> <parent@example.com>\r\n\
List-Id: Announce <announce.example.com>\r\n\
Precedence: bulk\r\n\
X-Not-Allowed: secret-ish\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Please review the plan.\r\n";

    const WITH_ATTACHMENT: &[u8] = b"From: a@example.com\r\nSubject: with file\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
--b1\r\nContent-Type: text/plain\r\n\r\nsee attached\r\n\
--b1\r\nContent-Type: application/pdf\r\n\
Content-Disposition: attachment; filename=\"a.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\nJVBERi0=\r\n--b1--\r\n";

    #[test]
    fn decodes_the_domain_fields() {
        let email = raw_email("acc-1", "UID1", PLAIN).expect("decode");
        assert_eq!(email.uid, "UID1");
        // The shared parser normalises ids without angle brackets.
        assert_eq!(email.message_id, "m1@example.com");
        assert_eq!(email.thread_id.as_deref(), Some("parent@example.com"));
        assert_eq!(email.from_name.as_deref(), Some("Ann Lee"));
        assert_eq!(email.from_email, "ann@example.com");
        assert_eq!(email.to, vec!["me@example.com", "bob@example.com"]);
        assert_eq!(email.cc, vec!["carol@example.com"]);
        assert_eq!(email.subject, "Quarterly plan");
        // 09:30+08:00 is 01:30Z; the instant is preserved.
        assert_eq!(email.sent_at.to_rfc3339(), "2026-11-10T01:30:00+00:00");
        assert!(email.body_text.contains("Please review the plan."));
        assert!(!email.has_attachments);
    }

    #[test]
    fn keeps_only_the_whitelisted_headers() {
        let email = raw_email("acc-1", "UID1", PLAIN).expect("decode");
        assert_eq!(
            email.headers.get("list-id").map(String::as_str),
            Some("Announce <announce.example.com>")
        );
        assert_eq!(
            email.headers.get("precedence").map(String::as_str),
            Some("bulk")
        );
        assert!(!email.headers.contains_key("x-not-allowed"));
        assert!(!email.headers.contains_key("subject"));
    }

    #[test]
    fn the_thread_hint_is_the_first_reference() {
        let raw = b"From: a@example.com\r\nSubject: re\r\n\
References: <root@example.com> <parent@example.com>\r\n\r\nbody\r\n";
        let email = raw_email("acc-1", "UID2", raw).expect("decode");
        // v1.1 `threadHint`: the FIRST References entry, so a v1.1-synced
        // account keeps the same thread keys (the shared parser spells ids
        // without angle brackets).
        assert_eq!(email.thread_id.as_deref(), Some("root@example.com"));
    }

    #[test]
    fn in_reply_to_beats_references() {
        let raw = b"From: a@example.com\r\nSubject: re\r\n\
In-Reply-To: <parent@example.com>\r\n\
References: <root@example.com> <parent@example.com>\r\n\r\nbody\r\n";
        let email = raw_email("acc-1", "UID2b", raw).expect("decode");
        assert_eq!(email.thread_id.as_deref(), Some("parent@example.com"));
    }

    #[test]
    fn missing_headers_get_stable_fallbacks() {
        let raw = b"From: a@example.com\r\nSubject: no ids\r\n\r\nbody\r\n";
        let email = raw_email("acc-1", "UID3", raw).expect("decode");
        assert_eq!(email.message_id, "<acc-1.UID3@mailcollect.local>");
        assert_eq!(email.thread_id, None);
        // No Date header: "now", never a fabricated server arrival time.
        assert!(email.sent_at.timestamp() > 0);
    }

    #[test]
    fn html_only_bodies_become_text() {
        let raw = b"From: a@example.com\r\nSubject: html\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<html><body><p>Hello&nbsp;<b>there</b></p></body></html>\r\n";
        let email = raw_email("acc-1", "UID4", raw).expect("decode");
        assert!(email.body_text.contains("Hello"), "{:?}", email.body_text);
        assert!(email.body_text.contains("there"), "{:?}", email.body_text);
        assert!(!email.body_text.contains('<'));
    }

    #[test]
    fn attachments_are_detected_without_decoding_them() {
        let email = raw_email("acc-1", "UID5", WITH_ATTACHMENT).expect("decode");
        assert!(email.has_attachments);
        assert!(email.body_text.contains("see attached"));
    }

    #[test]
    fn inline_parts_are_body_content_not_attachments() {
        // A `cid:` image is body content; only a real file counts as an
        // attachment (alignment with the shared parser's rule).
        let raw = b"From: a@example.com\r\nSubject: inline\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/related; boundary=\"b1\"\r\n\r\n\
--b1\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo\">\r\n\
--b1\r\nContent-Type: image/png\r\n\
Content-Disposition: inline; filename=\"logo.png\"\r\n\
Content-ID: <logo>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0=\r\n--b1--\r\n";
        let email = raw_email("acc-1", "UID7", raw).expect("decode");
        assert!(
            !email.has_attachments,
            "an inline image must not mark the message as carrying attachments"
        );
        let body = message_body("UID7", raw).expect("body");
        assert_eq!(body.attachments.len(), 1, "still listed for the renderer");
        assert!(body.attachments[0].inline);
    }

    #[test]
    fn a_message_body_lists_attachments_in_order() {
        let body = message_body("UID5", WITH_ATTACHMENT).expect("body");
        assert_eq!(body.id, "UID5");
        assert_eq!(body.folder_id, None);
        assert_eq!(body.received_at, None);
        assert!(!body.is_read);
        assert_eq!(body.attachments.len(), 1);
        assert_eq!(body.attachments[0].id, "0");
        assert_eq!(body.attachments[0].filename, "a.pdf");
        assert_eq!(body.attachments[0].mime_type, "application/pdf");
        assert!(!body.attachments[0].inline);
        assert!(body.text.contains("see attached"));
    }

    #[test]
    fn one_attachment_decodes_to_its_exact_bytes() {
        let data = attachment_at("UID5", WITH_ATTACHMENT, "0").expect("attachment");
        assert_eq!(data.info.filename, "a.pdf");
        assert_eq!(data.content, b"%PDF-".to_vec());
        assert_eq!(data.info.size, data.content.len() as u64);
    }

    #[test]
    fn attachment_index_errors_are_typed() {
        for bad in ["", "x", "-1", "1.5"] {
            let error = attachment_at("UID5", WITH_ATTACHMENT, bad).expect_err("bad id");
            assert_eq!(error.code(), MailErrorCode::Protocol, "{bad:?}");
        }
        let error = attachment_at("UID5", WITH_ATTACHMENT, "7").expect_err("out of range");
        assert_eq!(error.code(), MailErrorCode::Protocol);
        assert!(error.message().contains('7'));
    }

    #[test]
    fn payloads_without_a_header_block_are_typed_protocol_errors() {
        // A real mailbox can hold a message the parser refuses; the adapter must
        // name it (with the UIDL) rather than panic.
        let error = raw_email("acc-1", "UID6", b"nohdr\r\n").expect_err("not a message");
        assert_eq!(error.code(), MailErrorCode::Protocol);
        assert!(error.message().contains("UID6"), "{}", error.message());
        assert!(message_body("UID6", b"nohdr\r\n").is_err());
    }
}
