//! EWS item XML → contract types.
//!
//! Two paths, exactly like the reference implementation:
//! 1. `MimeContent` is present → parse the MIME bytes with the shared
//!    [`crate::mime`] parser (headers, bodies, threading hints, attachments).
//!    This is the normal sync path because the pipeline needs the
//!    RFC 2369/2919/3834 headers.
//! 2. `MimeContent` is absent or unparsable → assemble the message from the
//!    EWS typed fields (`Subject`, `Body`, `From`, `DateTimeSent`, …). Fewer
//!    headers, but never a dropped message.
//!
//! `bodyText` stays raw: quote/signature stripping is the pipeline lane's job
//! (`crate::mime::quoted`).

use chrono::{DateTime, FixedOffset, Utc};

use crate::autodiscover::{XmlElement, xml_attr, xml_first, xml_text};
use crate::mime::{normalize_message_id, parse_message, stable_message_id};
use crate::types::{AttachmentInfo, MessageBody, RawEmail};

use super::soap::{mailbox_addresses, parse_date, parse_integer};

/// Build a [`RawEmail`] from the MIME bytes of one item.
///
/// `None` when the bytes are not a message the shared parser accepts; the
/// caller then falls back to the typed fields instead of dropping the message.
#[must_use]
pub fn raw_email_from_mime(
    account_id: &str,
    uid: &str,
    mime: Vec<u8>,
    received_at: Option<DateTime<FixedOffset>>,
) -> Option<RawEmail> {
    let parsed = parse_message(&mime).ok()?;
    let message_id = parsed.message_id().map_or_else(
        || stable_message_id(account_id, uid),
        |id| format!("<{id}>"),
    );
    let thread_id = parsed.refs.thread_hint().map(str::to_owned);
    let sent_at = parsed
        .date
        .map(|value| value.fixed_offset())
        .or(received_at)
        .unwrap_or_else(|| Utc::now().fixed_offset());
    Some(RawEmail {
        uid: uid.to_owned(),
        message_id,
        thread_id,
        from_name: parsed.from_name,
        from_email: parsed.from_email,
        to: parsed.to,
        cc: parsed.cc,
        subject: parsed.subject,
        sent_at,
        body_text: parsed.text,
        // Inline images count as attachments on the wire (reference parity).
        has_attachments: !parsed.attachments.is_empty(),
        headers: parsed.headers,
    })
}

/// Assemble a [`RawEmail`] from the typed EWS fields (no MIME content).
#[must_use]
pub fn raw_email_from_item(
    account_id: &str,
    uid: &str,
    item: &XmlElement,
    received_at: Option<DateTime<FixedOffset>>,
) -> RawEmail {
    let (html, raw_text) = bodies(item);
    let body_text = match html.as_deref() {
        Some(html) => mail_parser::html_to_text(html),
        None => raw_text.unwrap_or_default(),
    };
    let (from_name, from_email) = sender_from_item(item);
    let sent_at = parse_date(xml_text(item, "DateTimeSent"))
        .or(received_at)
        .unwrap_or_else(|| Utc::now().fixed_offset());
    RawEmail {
        uid: uid.to_owned(),
        message_id: xml_text(item, "InternetMessageId")
            .and_then(|raw| normalize_message_id(&raw))
            .map_or_else(
                || stable_message_id(account_id, uid),
                |id| format!("<{id}>"),
            ),
        thread_id: None,
        from_name,
        from_email,
        to: mailbox_addresses(item, "ToRecipients"),
        cc: mailbox_addresses(item, "CcRecipients"),
        subject: xml_text(item, "Subject").unwrap_or_default(),
        sent_at,
        body_text,
        has_attachments: flag(xml_text(item, "HasAttachments")),
        headers: std::collections::BTreeMap::new(),
    }
}

/// The full message body for `get_message`.
#[must_use]
pub fn message_body_from_item(
    item: &XmlElement,
    fallback_id: &str,
    folder_id: Option<String>,
) -> MessageBody {
    let (html, raw_text) = bodies(item);
    let text = match (&html, raw_text) {
        (Some(html), _) => mail_parser::html_to_text(html),
        (None, Some(text)) => text,
        (None, None) => String::new(),
    };
    let (from_name, from_email) = sender_from_item(item);
    let received_at = parse_date(xml_text(item, "DateTimeReceived"));
    let sent_at = parse_date(xml_text(item, "DateTimeSent"))
        .or(received_at)
        .unwrap_or_else(|| Utc::now().fixed_offset());
    MessageBody {
        id: xml_first(item, "ItemId")
            .and_then(|id| xml_attr(id, "Id"))
            .unwrap_or(fallback_id)
            .to_owned(),
        folder_id,
        subject: xml_text(item, "Subject").unwrap_or_default(),
        from_name,
        from_email,
        to: mailbox_addresses(item, "ToRecipients"),
        cc: mailbox_addresses(item, "CcRecipients"),
        sent_at,
        received_at,
        is_read: flag(xml_text(item, "IsRead")),
        attachments: attachments_from_item(item),
        text,
        html,
    }
}

/// Non-inline files attached to one item.
#[must_use]
pub fn attachments_from_item(item: &XmlElement) -> Vec<AttachmentInfo> {
    let Some(container) = xml_first(item, "Attachments") else {
        return Vec::new();
    };
    let mut attachments = Vec::new();
    for attachment in &container.children {
        if attachment.name != "FileAttachment" {
            // ItemAttachment (an embedded message) cannot be downloaded as bytes.
            continue;
        }
        if let Some(info) = attachment_info(attachment) {
            attachments.push(info);
        }
    }
    attachments
}

/// The attachment metadata of one `FileAttachment` element.
#[must_use]
pub fn attachment_info(item: &XmlElement) -> Option<AttachmentInfo> {
    let id = xml_first(item, "AttachmentId").and_then(|id| xml_attr(id, "Id"))?;
    Some(AttachmentInfo {
        id: id.to_owned(),
        filename: xml_text(item, "Name").unwrap_or_else(|| "attachment".to_owned()),
        mime_type: xml_text(item, "ContentType")
            .unwrap_or_else(|| "application/octet-stream".to_owned()),
        size: parse_integer(xml_text(item, "Size")),
        inline: flag(xml_text(item, "IsInline")),
    })
}

/// `BodyType`-aware body extraction: `(html, plain_text)`.
fn bodies(item: &XmlElement) -> (Option<String>, Option<String>) {
    let Some(body) = xml_first(item, "Body") else {
        return (None, None);
    };
    let body_type = xml_attr(body, "BodyType")
        .unwrap_or_default()
        .to_ascii_uppercase();
    let text = body.text.trim().to_owned();
    match body_type.as_str() {
        "HTML" => (Some(text), None),
        "TEXT" => (None, Some(text)),
        // Unknown/absent BodyType: keep the text but do not pretend it is HTML.
        _ => (None, Some(text)),
    }
}

fn sender_from_item(item: &XmlElement) -> (Option<String>, String) {
    let Some(mailbox) = xml_first(item, "From").and_then(|from| xml_first(from, "Mailbox")) else {
        return (None, String::new());
    };
    (
        xml_text(mailbox, "Name"),
        xml_text(mailbox, "EmailAddress").unwrap_or_default(),
    )
}

/// Case-insensitive `"true"` flag, defaulting to false.
fn flag(value: Option<String>) -> bool {
    value
        .map(|value| value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_content_is_parsed_by_the_shared_parser() {
        let mime = concat!(
            "Message-ID: <m@example.com>\r\n",
            "From: Alice <alice@example.com>\r\n",
            "To: bob@example.com\r\n",
            "Subject: Hi\r\n",
            "Date: Tue, 04 Nov 2026 09:00:00 +0800\r\n",
            "List-Id: <news.example.com>\r\n",
            "In-Reply-To: <parent@example.com>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/plain; charset=\"utf-8\"\r\n",
            "\r\n",
            "Body"
        )
        .as_bytes()
        .to_vec();
        let email = raw_email_from_mime("acc", "item-1", mime, None).expect("parses");
        assert_eq!(email.message_id, "<m@example.com>");
        assert_eq!(email.thread_id.as_deref(), Some("parent@example.com"));
        assert_eq!(email.subject, "Hi");
        assert_eq!(email.from_name.as_deref(), Some("Alice"));
        assert_eq!(email.from_email, "alice@example.com");
        assert_eq!(email.to, vec!["bob@example.com".to_owned()]);
        assert_eq!(email.body_text.trim(), "Body");
        assert_eq!(
            email.headers.get("list-id").map(String::as_str),
            Some("<news.example.com>")
        );
    }

    #[test]
    fn unparsable_mime_returns_none_for_the_field_fallback() {
        assert!(raw_email_from_mime("acc", "item-1", Vec::new(), None).is_none());
    }

    #[test]
    fn an_html_field_body_is_converted_to_text_by_the_shared_converter() {
        let item = crate::autodiscover::parse_xml_document(
            "<t:Message xmlns:t=\"x\"><t:ItemId Id=\"i\"/>\
             <t:Body BodyType=\"HTML\">&lt;p&gt;Hi &amp;amp; bye&lt;/p&gt;</t:Body>\
             </t:Message>",
            "fixture",
        )
        .expect("parses");
        let body = message_body_from_item(&item, "i", None);
        assert_eq!(body.html.as_deref(), Some("<p>Hi &amp; bye</p>"));
        assert!(body.text.contains("Hi & bye"), "{}", body.text);
    }
}
