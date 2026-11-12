//! MIME → [`RawEmail`] / [`MessageBody`] for one message retrieved with `RETR`.
//!
//! ## Why the parse lives here (for now)
//!
//! `crate::mime` is the crate's designated parse boundary, but it is still a stub
//! on this branch, and this adapter must keep the workspace compiling. The
//! parsing below is therefore local and deliberately small: one
//! `mail_parser::Message` per retrieved message, mapped onto the frozen domain
//! types. When the shared boundary lands, the two conversion functions are the
//! only call sites that change — they take bytes and return domain values.
//!
//! ## POP3-specific rules
//!
//! - **No arrival time.** POP3 never reports a server arrival time, so
//!   [`crate::types::FetchResult::received_at_by_uid`] stays empty and
//!   `received_at` is `None`; `sent_at` comes from the `Date` header and is
//!   "now" only when that header is missing or unusable.
//! - **No read state.** `is_read` is always `false`: POP3 has no server-side
//!   flag, and read state is a local store decision.
//! - **No attachments fetched eagerly.** [`raw_email`] only reports whether
//!   attachments exist; [`attachment_at`] decodes exactly the one part the
//!   caller asked for.
//! - **Stable keys.** A missing `Message-ID` becomes
//!   `<account.uidl@mailcollect.local>`, so dedupe and threading keys are never
//!   empty.
//!
//! Quoted history and signatures are *not* stripped here (that is
//! `mc-pipeline`'s job), and only the nine allowed headers are carried over, so
//! an unfiltered header block never reaches storage or a model.

use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset, Utc};
use mail_parser::{AddressList, Message, MessageParser, MessagePart};

use crate::errors::MailError;
use crate::types::{AttachmentData, AttachmentInfo, MessageBody, RawEmail};

/// Headers the pipeline is allowed to reason about (RFC 2369/2919/3834 plus the
/// threading headers); lower-case keys, single-line values.
pub(crate) const ALLOWED_HEADERS: [&str; 9] = [
    "list-id",
    "list-unsubscribe",
    "list-post",
    "precedence",
    "auto-submitted",
    "return-path",
    "message-id",
    "in-reply-to",
    "references",
];

/// Domain used for the synthetic `Message-ID` of a header-less message.
const SYNTHETIC_DOMAIN: &str = "mailcollect.local";

/// Convert one retrieved message into a [`RawEmail`].
///
/// # Errors
///
/// [`crate::errors::MailErrorCode::Protocol`] when the bytes are not a message
/// at all. The caller burns the UIDL into the cursor and continues, so one
/// damaged message cannot wedge the account.
pub(crate) fn raw_email(account_id: &str, uidl: &str, raw: &[u8]) -> Result<RawEmail, MailError> {
    let message = parse(raw, uidl)?;
    Ok(RawEmail {
        uid: uidl.to_owned(),
        message_id: message_id(&message, account_id, uidl),
        thread_id: thread_hint(&message),
        from_name: from_name(&message),
        from_email: from_email(&message),
        to: addresses(message.to()),
        cc: addresses(message.cc()),
        subject: message.subject().unwrap_or_default().to_owned(),
        sent_at: sent_at(&message),
        body_text: body_text(&message),
        has_attachments: message.has_attachments(),
        headers: picked_headers(&message),
    })
}

/// Convert one retrieved message into a [`MessageBody`] for the reader pane.
///
/// `html` is returned **unsanitised**: the API boundary sanitises once, as the
/// type's contract states.
pub(crate) fn message_body(uidl: &str, raw: &[u8]) -> Result<MessageBody, MailError> {
    let message = parse(raw, uidl)?;
    let sent_at = sent_at(&message);
    let attachments = message
        .attachments()
        .enumerate()
        .map(|(index, part)| attachment_info(index, &part))
        .collect();
    Ok(MessageBody {
        id: uidl.to_owned(),
        // POP3 has no folder scope; the message lives in the one mailbox.
        folder_id: None,
        subject: message.subject().unwrap_or_default().to_owned(),
        from_name: from_name(&message),
        from_email: from_email(&message),
        to: addresses(message.to()),
        cc: addresses(message.cc()),
        sent_at,
        // POP3 never reports an arrival time.
        received_at: None,
        // POP3 has no server read flag; read state is local.
        is_read: false,
        attachments,
        text: body_text(&message),
        html: message.body_html(0).map(std::borrow::Cow::into_owned),
    })
}

/// Decode exactly one attachment part.
///
/// `attachment_id` is the decimal position in the list
/// [`message_body`] reported, which is what the reader pane hands back.
pub(crate) fn attachment_at(
    uidl: &str,
    raw: &[u8],
    attachment_id: &str,
) -> Result<AttachmentData, MailError> {
    let index = attachment_index(attachment_id)?;
    let message = parse(raw, uidl)?;
    let part = message.attachments().nth(index).ok_or_else(|| {
        MailError::protocol(format!("【POP3 取附件】这封邮件没有序号 {index} 的附件"))
    })?;
    Ok(AttachmentData {
        info: attachment_info(index, &part),
        content: part.decoded().into_owned(),
    })
}

/// Parse one message, naming the UIDL and size in the failure.
fn parse<'a>(raw: &'a [u8], uidl: &str) -> Result<Message<'a>, MailError> {
    MessageParser::new().parse(raw).ok_or_else(|| {
        MailError::protocol(format!(
            "POP3 拉取邮件：无法解析 MIME 结构（UIDL {uidl}，{} 字节）",
            raw.len()
        ))
    })
}

/// `Date:` as an absolute instant with its original offset.
fn sent_at(message: &Message<'_>) -> DateTime<FixedOffset> {
    message
        .date()
        .and_then(|date| DateTime::parse_from_rfc3339(&date.to_rfc3339()).ok())
        .unwrap_or_else(|| Utc::now().fixed_offset())
}

/// Plain text body, falling back to the HTML part rendered as text.
fn body_text(message: &Message<'_>) -> String {
    if let Some(text) = message.body_text(0) {
        return text.into_owned();
    }
    message
        .body_html(0)
        .map(|html| mail_parser::html_to_text(&html))
        .unwrap_or_default()
}

/// Flatten an address header into trimmed, non-empty `local@domain` strings.
fn addresses(list: Option<AddressList<'_>>) -> Vec<String> {
    let Some(list) = list else {
        return Vec::new();
    };
    list.mailboxes()
        .filter_map(|mailbox| mailbox.address())
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map(str::to_owned)
        .collect()
}

fn from_name(message: &Message<'_>) -> Option<String> {
    message
        .from()
        .and_then(|list| list.first())
        .and_then(|mailbox| mailbox.name())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn from_email(message: &Message<'_>) -> String {
    message
        .from()
        .and_then(|list| list.first())
        .and_then(|mailbox| mailbox.address())
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

/// The message's `Message-ID`, or the account/uid fallback.
fn message_id(message: &Message<'_>, account_id: &str, uidl: &str) -> String {
    message
        .message_id()
        .map(normalize_message_id)
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("<{account_id}.{uidl}@{SYNTHETIC_DOMAIN}>"))
}

/// The nearest ancestor: `In-Reply-To`, else the first `References` entry.
fn thread_hint(message: &Message<'_>) -> Option<String> {
    message
        .in_reply_to()
        .and_then(|list| list.first())
        .or_else(|| message.references().and_then(|list| list.first()))
        .map(normalize_message_id)
        .filter(|id| !id.is_empty())
}

/// The allow-listed headers, values folded to one line.
fn picked_headers(message: &Message<'_>) -> BTreeMap<String, String> {
    let headers = message.headers();
    let mut picked = BTreeMap::new();
    for name in ALLOWED_HEADERS {
        let Some(header) = headers.get(name) else {
            continue;
        };
        let value = fold_whitespace(&String::from_utf8_lossy(header.raw_value()));
        if !value.is_empty() {
            picked.insert(name.to_owned(), value);
        }
    }
    picked
}

/// Attachment metadata for one part; the id is its position in the list.
fn attachment_info(index: usize, part: &MessagePart<'_>) -> AttachmentInfo {
    AttachmentInfo {
        id: index.to_string(),
        filename: part
            .attachment_name()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or_else(|| format!("attachment-{}", index + 1), str::to_owned),
        mime_type: mime_type_of(part),
        size: part.decoded_len() as u64,
        inline: part.is_inline(),
    }
}

/// `type/subtype`, defaulting to `application/octet-stream`.
fn mime_type_of(part: &MessagePart<'_>) -> String {
    match part.content_type() {
        Some(content_type) if !content_type.ctype().is_empty() => {
            let subtype = content_type.subtype().unwrap_or("octet-stream");
            format!("{}/{}", content_type.ctype(), subtype)
        }
        _ => "application/octet-stream".to_owned(),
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

/// Collapse folding whitespace and line breaks into single spaces.
fn fold_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Put an identifier back into its canonical `<…>` form.
///
/// `mail-parser` strips the angle brackets from `Message-ID`, `In-Reply-To` and
/// `References`; re-adding them keeps `message_id` and `thread_id` in the same
/// spelling, which is what threading compares.
fn normalize_message_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.starts_with('<') && trimmed.ends_with('>') {
        trimmed.to_owned()
    } else {
        format!("<{trimmed}>")
    }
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
Date: Tue, 10 Nov 2026 09:30:00 +0800\r\n\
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
        assert_eq!(email.message_id, "<m1@example.com>");
        assert_eq!(email.thread_id.as_deref(), Some("<parent@example.com>"));
        assert_eq!(email.from_name.as_deref(), Some("Ann Lee"));
        assert_eq!(email.from_email, "ann@example.com");
        assert_eq!(email.to, vec!["me@example.com", "bob@example.com"]);
        assert_eq!(email.cc, vec!["carol@example.com"]);
        assert_eq!(email.subject, "Quarterly plan");
        assert_eq!(
            email.sent_at.to_rfc3339(),
            "2026-11-10T09:30:00+08:00",
            "the sender's offset is preserved"
        );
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
        assert_eq!(
            email.headers.get("message-id").map(String::as_str),
            Some("<m1@example.com>")
        );
        assert!(!email.headers.contains_key("x-not-allowed"));
        assert!(!email.headers.contains_key("subject"));
    }

    #[test]
    fn references_are_the_thread_fallback() {
        let raw = b"From: a@example.com\r\nSubject: re\r\n\
References: <root@example.com> <parent@example.com>\r\n\r\nbody\r\n";
        let email = raw_email("acc-1", "UID2", raw).expect("decode");
        assert_eq!(email.thread_id.as_deref(), Some("<root@example.com>"));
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
        // mail-parser rejects input with no header block; a real mailbox can
        // hold such a message, and the adapter must name it rather than panic.
        let error = raw_email("acc-1", "UID6", b"nohdr\r\n").expect_err("not a message");
        assert_eq!(error.code(), MailErrorCode::Protocol);
        assert!(error.message().contains("UID6"), "{}", error.message());
        assert!(error.message().contains("MIME"), "{}", error.message());
        assert!(message_body("UID6", b"nohdr\r\n").is_err());
    }

    #[test]
    fn message_ids_are_canonicalised() {
        assert_eq!(normalize_message_id("a@b"), "<a@b>");
        assert_eq!(normalize_message_id(" <a@b> "), "<a@b>");
        assert_eq!(normalize_message_id("   "), "");
    }
}
