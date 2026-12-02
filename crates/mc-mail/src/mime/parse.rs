//! MIME parsing into owned values (mail-parser).
//!
//! One raw message in (IMAP `BODY[]`, POP3 `RETR`, an `.eml` file), one
//! [`ParsedMessage`] out: decoded bodies, decoded headers, attachment bytes and
//! the reply structure. Nothing here executes, fetches or stores anything — the
//! HTML is handed over **unsanitised** so the caller decides the policy (see
//! [`super::sanitize`]) and the attachment bytes are inert.

use jiff::Timestamp;
use std::borrow::Cow;
use std::collections::BTreeMap;

use mail_parser::{AddressList, MessageParser, PartRole};

use crate::errors::MailError;
use crate::mime::headers::pick_headers;
use crate::mime::thread::{ThreadRefs, normalize_message_id};

/// One attachment, decoded to bytes.
///
/// The bytes are data only: nothing in this crate opens, renders or executes
/// an attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAttachment {
    /// File name (RFC 2231 / RFC 2047 already decoded), or a stable fallback.
    pub filename: String,
    /// MIME type, `application/octet-stream` when the part declared none.
    pub mime_type: String,
    /// Decoded size in bytes.
    pub size: u64,
    /// Whether the part is meant to render inside the body (`cid:` image).
    pub inline: bool,
    /// `Content-ID` without angle brackets, when present.
    pub content_id: Option<String>,
    /// Decoded body bytes.
    pub data: Vec<u8>,
}

/// A parsed message, protocol-neutral and owned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedMessage {
    /// Reply structure: own `Message-ID`, `In-Reply-To`, `References`.
    pub refs: ThreadRefs,
    /// Sender display name, when the header carried one.
    pub from_name: Option<String>,
    /// Sender address; empty when the `From` header was missing or unparsable.
    pub from_email: String,
    /// `To` mailboxes (group members flattened).
    pub to: Vec<String>,
    /// `Cc` mailboxes (group members flattened).
    pub cc: Vec<String>,
    /// Decoded subject.
    pub subject: String,
    /// `Date` header in UTC, when present and valid.
    pub date: Option<Timestamp>,
    /// Plain-text body; falls back to text converted from the HTML body.
    pub text: String,
    /// Raw HTML body, **not yet sanitised**.
    pub html: Option<String>,
    /// Allow-listed headers only (see [`super::headers`]).
    pub headers: BTreeMap<String, String>,
    /// Every attachment part, inline images included.
    pub attachments: Vec<ParsedAttachment>,
}

impl ParsedMessage {
    /// The message id without angle brackets, when the sender supplied one.
    #[must_use]
    pub fn message_id(&self) -> Option<&str> {
        self.refs.message_id.as_deref()
    }

    /// The message id, or the account/uid fallback when the sender omitted it.
    #[must_use]
    pub fn message_id_or<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.message_id().unwrap_or(fallback)
    }

    /// Whether the message carried a real (non-inline) attachment.
    #[must_use]
    pub fn has_attachments(&self) -> bool {
        self.attachments.iter().any(|attachment| !attachment.inline)
    }
}

/// Parse one raw RFC 5322 message.
///
/// # Errors
///
/// Returns [`MailError`] with code `protocol` when the bytes are not a message
/// at all (empty input, or a header block that cannot be parsed).
pub fn parse_message(raw: &[u8]) -> Result<ParsedMessage, MailError> {
    parse(raw, false)
}

/// Import rejects incomplete MIME and damaged transfer encodings for the whole batch.
pub fn parse_import(raw: &[u8]) -> Result<ParsedMessage, MailError> {
    parse(raw, true)
}

fn parse(raw: &[u8], strict: bool) -> Result<ParsedMessage, MailError> {
    let message = MessageParser::new()
        .parse(raw)
        .ok_or_else(|| MailError::protocol("MIME 解析失败：内容为空或不是 RFC 5322 邮件"))?;

    if strict
        && message
            .parts()
            .any(|part| part.has_problems() || !part.decoded_checked().1.is_empty())
    {
        return Err(MailError::protocol("MIME 缺少边界或无法解码"));
    }
    let sender = message.from().and_then(|list| list.first());
    let from_name = sender
        .and_then(|mailbox| mailbox.name())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let from_email = sender
        .and_then(|mailbox| mailbox.address())
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();

    let encrypted =
        crate::security::inspect(raw).encryption != mc_shared::security::Encryption::None;
    let html = (!encrypted)
        .then(|| {
            message
                .html_bodies()
                .find(|body| !body.trim().is_empty())
                .map(Cow::into_owned)
        })
        .flatten();
    let text = (!encrypted)
        .then(|| {
            message
                .text_bodies()
                .find(|body| !body.trim().is_empty())
                .map(Cow::into_owned)
        })
        .flatten()
        .or_else(|| {
            html.as_deref()
                .map(mail_parser::html_to_text)
                .filter(|text| !text.trim().is_empty())
        })
        .unwrap_or_default();

    let refs = ThreadRefs {
        message_id: message.message_id().and_then(normalize_message_id),
        in_reply_to: message
            .in_reply_to()
            .map(|list| list.iter().filter_map(normalize_message_id).collect())
            .unwrap_or_default(),
        references: message
            .references()
            .map(|list| list.iter().filter_map(normalize_message_id).collect())
            .unwrap_or_default(),
    };

    let headers = pick_headers(message.headers().iter().map(|header| {
        (
            header.raw_name(),
            String::from_utf8_lossy(header.raw_value()),
        )
    }));

    let attachments = message
        .parts()
        .filter(|part| {
            !encrypted
                && matches!(part.role(), PartRole::MediaBody | PartRole::Attachment)
                && !part.content_type().is_some_and(|mime| {
                    mime.ctype().eq_ignore_ascii_case("application")
                        && matches!(
                            mime.subtype(),
                            Some("pgp-signature" | "pkcs7-signature" | "x-pkcs7-signature")
                        )
                })
        })
        .enumerate()
        .map(|(index, part)| ParsedAttachment {
            filename: part
                .attachment_name()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map_or_else(|| format!("attachment-{}", index + 1), str::to_owned),
            mime_type: mime_type_of(&part),
            size: part.decoded_len() as u64,
            inline: part.is_inline(),
            content_id: part
                .content_id()
                .and_then(normalize_message_id)
                .or_else(|| part.content_id().map(str::trim).map(str::to_owned)),
            data: part.decoded().into_owned(),
        })
        .collect();

    Ok(ParsedMessage {
        refs,
        from_name,
        from_email,
        to: collect_mailboxes(message.to().as_ref()),
        cc: collect_mailboxes(message.cc().as_ref()),
        subject: message.subject().unwrap_or_default().to_owned(),
        date: message
            .date()
            .and_then(|date| Timestamp::from_second(date.to_timestamp()).ok()),
        text,
        html,
        headers,
        attachments,
    })
}

/// `type/subtype` for a part, defaulting to `application/octet-stream`.
fn mime_type_of(part: &mail_parser::MessagePart<'_>) -> String {
    match part.content_type() {
        Some(content_type) if !content_type.ctype().is_empty() => {
            let subtype = content_type.subtype().unwrap_or("octet-stream");
            format!("{}/{}", content_type.ctype(), subtype)
        }
        _ => "application/octet-stream".to_owned(),
    }
}

/// Parses a permitted Reply-To header as addresses through the MIME parser.
#[must_use]
pub fn parse_reply_to(value: &str) -> Vec<String> {
    if value.contains(['\r', '\n']) {
        return Vec::new();
    }
    let message = format!("Reply-To: {value}\r\n\r\n");
    MessageParser::new()
        .parse(message.as_bytes())
        .map_or_else(Vec::new, |parsed| {
            collect_mailboxes(parsed.reply_to().as_ref())
        })
}

/// Flatten an address list into `local@domain` strings (group members included).
fn collect_mailboxes(list: Option<&AddressList<'_>>) -> Vec<String> {
    list.map(|list| {
        list.mailboxes()
            .filter_map(|mailbox| mailbox.address())
            .map(str::trim)
            .filter(|address| !address.is_empty())
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hostile message: encoded subject, plain + HTML alternative, inline
    /// image, a real attachment, unfiltered headers and reply structure.
    /// The bytes live in `fixtures/hostile.eml` so a reviewer can read them.
    const HOSTILE_EML: &[u8] = include_bytes!("fixtures/hostile.eml");

    #[test]
    fn hostile_message_parses_into_owned_values() {
        let parsed = parse_message(HOSTILE_EML).expect("hostile fixture must parse");

        assert_eq!(parsed.subject, "合同审批");
        assert_eq!(parsed.from_email, "zhang@example.com");
        assert_eq!(parsed.from_name.as_deref(), Some("张三"));
        assert_eq!(
            parsed.to,
            vec!["ann@example.com".to_owned(), "bob@example.com".to_owned()]
        );
        assert_eq!(parsed.cc, vec!["carol@example.com".to_owned()]);
        assert_eq!(parsed.message_id(), Some("me@example.com"));
        assert_eq!(parsed.refs.in_reply_to, vec!["parent@example.com"]);
        assert_eq!(
            parsed.refs.references,
            vec![
                "root@example.com".to_owned(),
                "parent@example.com".to_owned()
            ]
        );
        assert_eq!(
            parsed.date.map(|date| date.as_second()),
            Some(1_767_578_400)
        );

        assert_eq!(parsed.text, "plain body");
        assert!(
            parsed
                .html
                .as_deref()
                .unwrap_or_default()
                .contains("<script>")
        );
        assert_eq!(
            parsed.headers.get("list-id").map(String::as_str),
            Some("Announce <announce.example>")
        );
        assert!(
            !parsed.headers.contains_key("x-unfiltered"),
            "the allow-list is the contract, not a convention"
        );

        assert_eq!(parsed.attachments.len(), 2);
        let inline = &parsed.attachments[0];
        assert_eq!(inline.filename, "logo.png");
        assert_eq!(inline.mime_type, "image/png");
        assert!(inline.inline);
        assert_eq!(inline.content_id.as_deref(), Some("logo@example.com"));
        assert_eq!(inline.data, b"hello");

        let document = &parsed.attachments[1];
        assert_eq!(document.filename, "contract.pdf");
        assert_eq!(document.mime_type, "application/pdf");
        assert!(!document.inline);
        assert_eq!(document.data, b"%PDF-1.4");
        assert!(parsed.has_attachments());
    }

    #[test]
    fn html_only_message_falls_back_to_converted_text() {
        let raw = "From: ann@example.com\r\n\
Subject: html only\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<div>第一行</div><div>第二行</div>\r\n";
        let parsed = parse_message(raw.as_bytes()).expect("html-only fixture must parse");
        assert!(parsed.text.contains("第一行"));
        assert!(parsed.text.contains("第二行"));
        assert!(parsed.html.is_some());
        assert!(!parsed.has_attachments());
    }

    #[test]
    fn missing_message_id_is_reported_not_invented() {
        let raw = b"From: ann@example.com\r\nSubject: no id\r\n\r\nbody\r\n";
        let parsed = parse_message(raw).expect("message without Message-ID");
        assert_eq!(parsed.message_id(), None);
        assert_eq!(
            parsed.message_id_or("<acc.7@mailcollect.local>"),
            "<acc.7@mailcollect.local>"
        );
    }

    #[test]
    fn garbage_input_is_a_typed_error_not_a_panic() {
        let error = parse_message(b"").expect_err("empty input cannot parse");
        assert_eq!(error.code(), crate::errors::MailErrorCode::Protocol);
    }

    #[test]
    fn attachment_without_a_declared_type_is_octet_stream() {
        let raw = b"From: ann@example.com\r\n\
Subject: odd part\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b\"\r\n\
\r\n\
--b\r\n\
Content-Disposition: attachment; filename=\"blob\"\r\n\
\r\n\
\x00\x01\x02\r\n\
--b--\r\n";
        let parsed = parse_message(raw).expect("fixture must parse");
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0].filename, "blob");
        assert_eq!(parsed.attachments[0].mime_type, "application/octet-stream");
    }
}
