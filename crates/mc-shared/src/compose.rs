//! The same offline HTML policy and signature composition for preview and delivery.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use crate::domain::OutgoingMessage;

pub const SIGNATURE_HTML_KEY: &str = "signatureHtml";
pub const SIGNATURE_HTML_MAX_BYTES: usize = 16 * 1024;

static COMPOSE_HTML: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
    let mut builder = ammonia::Builder::default();
    builder.tags(HashSet::from([
        "a",
        "b",
        "blockquote",
        "br",
        "code",
        "del",
        "div",
        "em",
        "h1",
        "h2",
        "h3",
        "hr",
        "i",
        "li",
        "ol",
        "p",
        "pre",
        "s",
        "span",
        "strong",
        "sub",
        "sup",
        "table",
        "tbody",
        "td",
        "th",
        "thead",
        "tr",
        "u",
        "ul",
    ]));
    builder.tag_attributes(HashMap::new());
    builder.generic_attributes(HashSet::new());
    builder.link_rel(None);
    builder.clean_content_tags(HashSet::from([
        "script", "style", "iframe", "object", "embed", "svg",
    ]));
    builder
});

/// Purges active markup and resource attributes before writing an edited body or previewing it.
#[must_use]
pub fn clean_html(html: &str) -> String {
    COMPOSE_HTML.clean(html).to_string()
}

#[must_use]
pub fn plain_fallback(cleaned: &str) -> String {
    mail_parser::html_to_text(cleaned).trim().to_owned()
}

/// Limits the input and cleaned serialization independently.
pub fn clean_signature(html: &str) -> Result<String, SignatureTooLong> {
    if html.len() > SIGNATURE_HTML_MAX_BYTES {
        return Err(SignatureTooLong);
    }
    let cleaned = clean_html(html);
    if cleaned.len() > SIGNATURE_HTML_MAX_BYTES {
        return Err(SignatureTooLong);
    }
    Ok(cleaned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureTooLong;

/// Builds an ephemeral preview/delivery copy. Never save its bodies into a draft or queue.
#[must_use]
pub fn with_signature(
    message: &OutgoingMessage,
    plain: Option<&str>,
    html: Option<&str>,
) -> OutgoingMessage {
    let mut prepared = message.clone();
    prepared.body_html = prepared.body_html.as_deref().map(clean_html);
    if !message.include_signature {
        return prepared;
    }
    let html = html
        .and_then(|html| clean_signature(html).ok())
        .filter(|value| !plain_fallback(value).is_empty());
    let text = plain
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| html.as_deref().map(plain_fallback));
    if let Some(text) = &text {
        let body = prepared.body_text.trim_end();
        prepared.body_text = if body.is_empty() {
            text.clone()
        } else {
            format!("{body}\r\n\r\n{text}")
        };
    }
    if let Some(body) = prepared.body_html.as_mut() {
        if let Some(html) = html {
            body.push_str("<div>");
            body.push_str(&html);
            body.push_str("</div>");
        } else if let Some(text) = text {
            body.push_str("<p>");
            body.push_str(
                &escape_text(&text)
                    .replace("\r\n", "\n")
                    .replace('\n', "<br>"),
            );
            body.push_str("</p>");
        }
    }
    prepared
}

#[must_use]
pub fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitization_and_plain_fallback_keep_only_visible_content() {
        let body = clean_html(
            "<p>项目<strong>计划</strong></p><script>drop</script><img src='https://fixture.invalid/a'><a href='https://fixture.invalid/b' onclick='drop'>名字</a>",
        );
        assert!(!body.contains("fixture.invalid") && !body.contains("drop"));
        assert!(body.contains("<strong>计划</strong>"));
        assert!(plain_fallback(&body).contains("名字"));
    }

    #[test]
    fn signatures_are_independent_and_delivery_does_not_mutate_the_snapshot() {
        let mut message = OutgoingMessage {
            body_html: Some("<p>ok</p>".into()),
            body_text: "ok".into(),
            ..OutgoingMessage::default()
        };
        let a = with_signature(&message, Some("A text"), Some("<em>A HTML</em>"));
        let b = with_signature(&message, None, Some("<strong>B HTML</strong>"));
        assert_eq!(a.body_text, "ok\r\n\r\nA text");
        assert!(
            a.body_html
                .as_deref()
                .is_some_and(|body| body.contains("<em>A HTML</em>"))
        );
        assert_eq!(b.body_text, "ok\r\n\r\nB HTML");
        assert_eq!(message.body_text, "ok");
        message.include_signature = false;
        assert_eq!(
            with_signature(&message, Some("a"), Some("<em>b</em>")),
            message
        );
    }
}
