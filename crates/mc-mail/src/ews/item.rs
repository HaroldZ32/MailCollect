//! EWS item XML → contract types.
//!
//! Two paths, exactly like the reference implementation:
//! 1. `MimeContent` is present → parse the MIME bytes with `mail-parser`
//!    (headers, bodies, threading hints). This is the normal sync path because
//!    the pipeline needs the RFC 2369/2919/3834 headers.
//! 2. `MimeContent` is absent or unparsable → assemble the message from the
//!    EWS typed fields (`Subject`, `Body`, `From`, `DateTimeSent`, …). Fewer
//!    headers, but never a dropped message.
//!
//! `bodyText` stays raw: quote/signature stripping is the pipeline lane's job.

use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset, NaiveDate, TimeZone as _, Utc};
use mail_parser::{Address, MessageParser};

use crate::autodiscover::{XmlElement, xml_attr, xml_first, xml_text};
use crate::types::{AttachmentInfo, MessageBody, RawEmail};

use super::soap::{mailbox_addresses, parse_date, parse_integer};

/// The headers the pipeline is allowed to reason about (the `RawEmail.headers`
/// contract). Anything else is neither stored nor sent to a model.
pub const ALLOWED_HEADERS: [&str; 9] = [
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

/// Build a [`RawEmail`] from the MIME bytes of one item.
///
/// `None` when the bytes are not a message the parser accepts; the caller then
/// falls back to the typed fields instead of dropping the message.
#[must_use]
pub fn raw_email_from_mime(
    account_id: &str,
    uid: &str,
    mime: Vec<u8>,
    received_at: Option<DateTime<FixedOffset>>,
) -> Option<RawEmail> {
    let message = MessageParser::default().parse_owned(mime)?;
    let (from_name, from_email) = sender(&message);
    let headers = pick_headers(&message);
    let sent_at = message
        .date()
        .and_then(parser_datetime)
        .or(received_at)
        .unwrap_or_else(|| Utc::now().fixed_offset());
    let message_id = message
        .message_id()
        .map(normalize_message_id)
        .unwrap_or_else(|| format!("<{account_id}.{uid}@mailcollect.local>"));
    let thread_id = thread_hint(&headers);
    Some(RawEmail {
        uid: uid.to_owned(),
        message_id,
        thread_id,
        from_name,
        from_email,
        to: collect_addresses(message.to()),
        cc: collect_addresses(message.cc()),
        subject: message.subject().unwrap_or_default().to_owned(),
        sent_at,
        body_text: message
            .body_text(0)
            .map(|text| text.into_owned())
            .unwrap_or_default(),
        has_attachments: message.attachments().next().is_some(),
        headers,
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
        Some(html) => body_text_from_html(html),
        None => raw_text.unwrap_or_default(),
    };
    let (from_name, from_email) = sender_from_item(item);
    let sent_at = parse_date(xml_text(item, "DateTimeSent"))
        .or(received_at)
        .unwrap_or_else(|| Utc::now().fixed_offset());
    RawEmail {
        uid: uid.to_owned(),
        message_id: xml_text(item, "InternetMessageId")
            .as_deref()
            .map(normalize_message_id)
            .unwrap_or_else(|| format!("<{account_id}.{uid}@mailcollect.local>")),
        thread_id: None,
        from_name,
        from_email,
        to: mailbox_addresses(item, "ToRecipients"),
        cc: mailbox_addresses(item, "CcRecipients"),
        subject: xml_text(item, "Subject").unwrap_or_default(),
        sent_at,
        body_text,
        has_attachments: flag(xml_text(item, "HasAttachments")),
        headers: BTreeMap::new(),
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
        (Some(html), _) => body_text_from_html(html),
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
        let Some(id) = xml_first(attachment, "AttachmentId").and_then(|id| xml_attr(id, "Id"))
        else {
            continue;
        };
        attachments.push(AttachmentInfo {
            id: id.to_owned(),
            filename: xml_text(attachment, "Name").unwrap_or_else(|| "attachment".to_owned()),
            mime_type: xml_text(attachment, "ContentType")
                .unwrap_or_else(|| "application/octet-stream".to_owned()),
            size: parse_integer(xml_text(attachment, "Size")),
            inline: flag(xml_text(attachment, "IsInline")),
        });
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

fn sender(message: &mail_parser::Message<'_>) -> (Option<String>, String) {
    let Some(list) = message.from() else {
        return (None, String::new());
    };
    for address in list.iter() {
        if let Address::Mailbox(mailbox) = address {
            return (
                mailbox.name().map(str::to_owned),
                mailbox.address().unwrap_or_default().to_owned(),
            );
        }
    }
    (None, String::new())
}

fn collect_addresses(list: Option<mail_parser::AddressList<'_>>) -> Vec<String> {
    let mut addresses = Vec::new();
    let Some(list) = list else {
        return addresses;
    };
    for address in list.iter() {
        match address {
            Address::Mailbox(mailbox) => {
                if let Some(value) = mailbox.address() {
                    addresses.push(value.to_owned());
                }
            }
            Address::Group(group) => {
                for member in group.mailboxes() {
                    if let Some(value) = member.address() {
                        addresses.push(value.to_owned());
                    }
                }
            }
        }
    }
    addresses
}

fn pick_headers(message: &mail_parser::Message<'_>) -> BTreeMap<String, String> {
    let mut picked = BTreeMap::new();
    for header in message.headers() {
        let name = header.raw_name().to_ascii_lowercase();
        if !ALLOWED_HEADERS.contains(&name.as_str()) {
            continue;
        }
        let value = String::from_utf8_lossy(header.raw_value());
        let normalized = collapse_whitespace(&value);
        if !normalized.is_empty() {
            picked.insert(name, normalized);
        }
    }
    picked
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `Message-ID` with angle brackets, exactly once.
fn normalize_message_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('<') && trimmed.ends_with('>') {
        trimmed.to_owned()
    } else {
        format!("<{trimmed}>")
    }
}

/// The threading hint both MIME adapters share: the first `References` id, or
/// `In-Reply-To`.
fn thread_hint(headers: &BTreeMap<String, String>) -> Option<String> {
    let candidate = headers
        .get("references")
        .and_then(|value| value.split_whitespace().next())
        .or_else(|| headers.get("in-reply-to").map(String::as_str))?;
    let trimmed = candidate
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parser_datetime(value: mail_parser::DateTime) -> Option<DateTime<FixedOffset>> {
    let offset_seconds = i32::from(value.tz_hour) * 3_600 + i32::from(value.tz_minute) * 60;
    let offset_seconds = if value.tz_before_gmt {
        -offset_seconds
    } else {
        offset_seconds
    };
    let offset = FixedOffset::east_opt(offset_seconds)?;
    let date = NaiveDate::from_ymd_opt(
        i32::from(value.year),
        u32::from(value.month),
        u32::from(value.day),
    )?;
    let time = date.and_hms_opt(
        u32::from(value.hour),
        u32::from(value.minute),
        u32::from(value.second),
    )?;
    offset.from_local_datetime(&time).single()
}

/// HTML → plain text, mirroring the reference `htmlToText` (no regex crate):
/// drop `style`/`script` bodies, turn block boundaries into newlines, strip the
/// remaining tags, decode the handful of entities the reference decodes, then
/// trim.
#[must_use]
pub fn body_text_from_html(html: &str) -> String {
    let without_styles = strip_element(html, "style");
    let without_blocks = strip_element(&without_styles, "script");
    let mut text = String::with_capacity(without_blocks.len());
    let mut rest = without_blocks.as_str();
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        match rest[start..].find('>') {
            Some(end) => {
                let tag = rest[start + 1..start + end].trim().to_ascii_lowercase();
                if produces_break(&tag) {
                    text.push('\n');
                }
                rest = &rest[start + end + 1..];
            }
            None => {
                text.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    text.push_str(rest);
    normalize_lines(&decode_entities(&text))
}

fn produces_break(tag: &str) -> bool {
    tag.starts_with("br")
        || tag.starts_with("/p")
        || tag.starts_with("/div")
        || tag.starts_with("/li")
        || tag.starts_with("/tr")
        || is_heading_close(tag)
}

fn is_heading_close(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    bytes.len() == 3 && bytes.starts_with(b"/h") && (b'1'..=b'6').contains(&bytes[2])
}

/// Remove `<name …>…</name>` (case-insensitive); an unclosed element drops the
/// remainder, matching an unterminated regex match in the reference.
fn strip_element(html: &str, name: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;
    while let Some(relative) = lower[cursor..].find(&open) {
        let start = cursor + relative;
        out.push_str(&html[cursor..start]);
        match lower[start..].find(&close) {
            Some(end) => cursor = start + end + close.len(),
            None => {
                cursor = html.len();
                break;
            }
        }
    }
    out.push_str(&html[cursor..]);
    out
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find(';') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let entity = rest[start + 1..start + end].to_ascii_lowercase();
        let replacement = match entity.as_str() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ => None,
        };
        match replacement {
            Some(character) => {
                out.push(character);
                rest = &rest[start + end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[start + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Trim trailing blanks before newlines, collapse 3+ newlines to 2, trim ends.
fn normalize_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = 0usize;
    for line in text.split('\n') {
        let line = line.trim_end_matches([' ', '\t']);
        if line.is_empty() {
            pending += 1;
            continue;
        }
        if !out.is_empty() {
            for _ in 0..pending.clamp(1, 2) {
                out.push('\n');
            }
        }
        out.push_str(line);
        pending = 0;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_to_text_mirrors_the_reference_shape() {
        let html = "<style>p{}</style><p>Hello&nbsp;<b>world</b>&amp; bye</p><script>x()</script>";
        assert_eq!(body_text_from_html(html), "Hello world& bye");
        assert_eq!(body_text_from_html("<br>a<br/>b"), "a\nb");
        assert_eq!(body_text_from_html("<div>x</div><div>y</div>"), "x\ny");
        assert_eq!(body_text_from_html("&lt;tag&gt;").as_str(), "<tag>");
    }

    #[test]
    fn message_ids_get_exactly_one_pair_of_brackets() {
        assert_eq!(normalize_message_id("m@example.com"), "<m@example.com>");
        assert_eq!(normalize_message_id("<m@example.com>"), "<m@example.com>");
    }

    #[test]
    fn thread_hint_prefers_references_then_in_reply_to() {
        let mut headers = BTreeMap::new();
        headers.insert("references".to_owned(), "<a@x> <b@x>".to_owned());
        headers.insert("in-reply-to".to_owned(), "<b@x>".to_owned());
        assert_eq!(thread_hint(&headers).as_deref(), Some("a@x"));
        headers.remove("references");
        assert_eq!(thread_hint(&headers).as_deref(), Some("b@x"));
    }
}
