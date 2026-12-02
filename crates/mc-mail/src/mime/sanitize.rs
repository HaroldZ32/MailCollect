//! HTML sanitisation (AC-M1-10): ammonia allow-list, no executable content,
//! remote sub-resources blocked until the user opts in.
//!
//! The policy is the frozen C2 rule: `script` / `iframe` / `on*` handlers /
//! `javascript:` URLs never survive, and a body that references the network
//! (`<img src="https://…">`, `background`, `poster`, `srcset`) issues **no
//! request** while remote content is blocked — the attribute is dropped and
//! [`SanitizedHtml::remote_content_blocked`] tells the UI to offer the opt-in.
//! Links (`<a href>`) are kept: a link only loads when the user clicks it.
//!
//! Allow-list source: the v1.1 reference sanitiser
//! (`apps/server/src/routes/mail.ts`, `sanitizeHtml`). One deliberate
//! difference: ammonia marks every link `rel="noopener noreferrer"` by default,
//! which the hand-written reference did not; the stricter form is kept.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ammonia::Builder;

/// Elements that may appear in a rendered body.
const ALLOWED_TAGS: &[&str] = &[
    "a",
    "abbr",
    "address",
    "article",
    "aside",
    "b",
    "bdi",
    "bdo",
    "big",
    "blockquote",
    "br",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "dd",
    "del",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "font",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "main",
    "mark",
    "nav",
    "ol",
    "p",
    "pre",
    "q",
    "rp",
    "rt",
    "ruby",
    "s",
    "samp",
    "section",
    "small",
    "span",
    "strike",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "time",
    "tr",
    "u",
    "ul",
    "wbr",
];

/// Elements removed **with their content**: scripts, styles, and every
/// embedding or executable container the reference dropped wholesale.
const CLEAN_CONTENT_TAGS: &[&str] = &[
    "applet",
    "area",
    "audio",
    "base",
    "basefont",
    "bgsound",
    "canvas",
    "datalist",
    "dialog",
    "embed",
    "fieldset",
    "frame",
    "frameset",
    "iframe",
    "input",
    "keygen",
    "link",
    "math",
    "meta",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "optgroup",
    "option",
    "output",
    "param",
    "plaintext",
    "script",
    "select",
    "source",
    "style",
    "svg",
    "template",
    "textarea",
    "title",
    "track",
    "video",
    "xmp",
    "marquee",
];

/// Attributes allowed on every element (`rel` is deliberately absent: ammonia
/// owns it through `link_rel`).
const GLOBAL_ATTRIBUTES: &[&str] = &["dir", "lang", "title"];

/// Per-element attributes; anything outside this table is dropped.
const TAG_ATTRIBUTES: &[(&str, &[&str])] = &[
    ("a", &["href", "name", "target", "title"]),
    ("abbr", &["title"]),
    ("blockquote", &["cite"]),
    ("caption", &["align"]),
    ("center", &["align"]),
    ("col", &["align", "span", "valign", "width"]),
    ("colgroup", &["align", "span", "valign", "width"]),
    ("del", &["cite", "datetime"]),
    ("div", &["align"]),
    ("font", &["color", "face", "size"]),
    ("h1", &["align"]),
    ("h2", &["align"]),
    ("h3", &["align"]),
    ("h4", &["align"]),
    ("h5", &["align"]),
    ("h6", &["align"]),
    ("hr", &["align", "noshade", "size", "width"]),
    (
        "img",
        &[
            "align", "alt", "border", "height", "hspace", "src", "title", "vspace", "width",
        ],
    ),
    ("ins", &["cite", "datetime"]),
    ("li", &["type", "value"]),
    ("ol", &["start", "type"]),
    ("p", &["align"]),
    ("pre", &["width"]),
    ("q", &["cite"]),
    (
        "table",
        &[
            "align",
            "bgcolor",
            "border",
            "cellpadding",
            "cellspacing",
            "summary",
            "width",
        ],
    ),
    ("tbody", &["align", "valign"]),
    (
        "td",
        &[
            "abbr", "align", "bgcolor", "colspan", "headers", "height", "nowrap", "rowspan",
            "scope", "valign", "width",
        ],
    ),
    ("tfoot", &["align", "valign"]),
    (
        "th",
        &[
            "abbr", "align", "bgcolor", "colspan", "headers", "height", "nowrap", "rowspan",
            "scope", "valign", "width",
        ],
    ),
    ("thead", &["align", "valign"]),
    ("time", &["datetime"]),
    ("tr", &["align", "bgcolor", "valign"]),
    ("ul", &["type"]),
];

/// URL schemes a body may reference (`cid:` is a body-local inline image).
const URL_SCHEMES: &[&str] = &["http", "https", "mailto", "cid"];

/// Attributes that make the renderer fetch something.
const RESOURCE_ATTRIBUTES: &[&str] = &[
    "src",
    "srcset",
    "background",
    "poster",
    "dynsrc",
    "lowsrc",
    "longdesc",
];

/// Whether remote sub-resources are fetched while rendering a body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemoteContent {
    /// M1 default: an embed pointing at the network is removed, so rendering
    /// the body issues no request. [`SanitizedHtml::remote_content_blocked`]
    /// reports whether anything was removed, and the UI offers the opt-in.
    #[default]
    Block,
    /// M2 per-message opt-in: remote URLs are preserved.
    Allow,
}

/// A sanitised body plus what the policy did to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SanitizedHtml {
    /// The sanitised markup, safe to hand to a renderer.
    pub html: String,
    /// Whether at least one remote sub-resource was removed because of
    /// [`RemoteContent::Block`].
    pub remote_content_blocked: bool,
    /// How many remote sub-resources were removed (for the banner count).
    pub blocked_remote_count: usize,
}

impl SanitizedHtml {
    /// The sanitised markup as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.html
    }

    /// Whether the sanitised body is empty (a body of only scripts/quotes).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.html.trim().is_empty()
    }
}

/// Sanitise a body with the M1 policy (remote content blocked).
#[must_use]
pub fn sanitize_html(raw: &str) -> SanitizedHtml {
    sanitize_html_with(raw, RemoteContent::Block)
}

/// Sanitise a body under an explicit remote-content policy.
#[must_use]
pub fn sanitize_html_with(raw: &str, policy: RemoteContent) -> SanitizedHtml {
    let (builder, blocked) = builder(policy);
    let html = builder.clean(raw).to_string();
    let blocked_remote_count = blocked.load(Ordering::Relaxed);
    SanitizedHtml {
        html,
        remote_content_blocked: blocked_remote_count > 0,
        blocked_remote_count,
    }
}

/// Sanitizes a message and replaces each approved image source with a local ID.
/// All other image sources are removed, including relative paths and data URLs.
pub fn inert_remote_images(
    raw: &str,
    plan_image: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> String {
    let (mut builder, _) = builder(RemoteContent::Allow);
    builder.add_url_schemes(["cid"]);
    builder.attribute_filter(move |element, attribute, value| {
        if element == "img" && attribute == "src" {
            return plan_image(value).map(|id| Cow::Owned(format!("cid:{id}")));
        }
        Some(Cow::Borrowed(value))
    });
    builder.clean(raw).to_string()
}

/// Build a configured sanitiser for one pass.
///
/// The `Arc<AtomicUsize>` counts removed remote sub-resources for *this* pass;
/// the builder is per call because `attribute_filter` captures that counter and
/// a shared builder would mix concurrent messages' counts.
fn builder(policy: RemoteContent) -> (Builder<'static>, Arc<AtomicUsize>) {
    let blocked = Arc::new(AtomicUsize::new(0));
    let mut builder = Builder::default();
    builder
        .tags(ALLOWED_TAGS.iter().copied().collect::<HashSet<&str>>())
        .clean_content_tags(
            CLEAN_CONTENT_TAGS
                .iter()
                .copied()
                .collect::<HashSet<&str>>(),
        )
        .generic_attributes(GLOBAL_ATTRIBUTES.iter().copied().collect::<HashSet<&str>>())
        .url_schemes(URL_SCHEMES.iter().copied().collect::<HashSet<&str>>());
    for (tag, attributes) in TAG_ATTRIBUTES {
        builder.add_tag_attributes(tag, *attributes);
    }
    if policy == RemoteContent::Block {
        let counter = Arc::clone(&blocked);
        builder.attribute_filter(move |_element, attribute, value| {
            if is_resource_attribute(attribute) && is_remote_url(value) {
                counter.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            Some(Cow::Borrowed(value))
        });
    }
    (builder, blocked)
}

/// Whether the attribute makes the renderer load something.
fn is_resource_attribute(attribute: &str) -> bool {
    RESOURCE_ATTRIBUTES.contains(&attribute)
}

/// Whether a URL points at the network.
///
/// Whitespace and control characters are removed first, the way a browser
/// normalises a URL before resolving it, so `"  h\tttps://…"` is recognised.
fn is_remote_url(value: &str) -> bool {
    let compact: String = value
        .chars()
        .filter(|ch| !ch.is_whitespace() && !ch.is_control())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    compact.starts_with("http://") || compact.starts_with("https://") || compact.starts_with("//")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sanitized(raw: &str) -> String {
        sanitize_html(raw).html
    }

    /// A hostile body has to lose every executable construct.
    #[test]
    fn scripts_and_handlers_never_survive() {
        let cleaned = sanitized(
            "<script>window.evil = 1</script>\
             <p onclick=\"steal()\" onmouseover='x()'>hi</p>\
             <img src=\"x.png\" onerror=\"alert(1)\">\
             <body onload=\"boot()\">",
        );
        assert_eq!(cleaned, "<p>hi</p><img src=\"x.png\">");
        assert!(!cleaned.contains("onclick"));
        assert!(!cleaned.contains("onerror"));
        assert!(!cleaned.contains("onload"));
        assert!(!cleaned.contains("script"));
    }

    #[test]
    fn embedded_documents_are_dropped_with_their_content() {
        let cleaned = sanitized(
            "<iframe src=\"https://evil.example/frame\">fallback</iframe>\
             <object data=\"x.swf\">obj</object>\
             <embed src=\"x.swf\">\
             <svg onload=\"alert(1)\"><circle/></svg>\
             <style>body { background: url(https://evil.example/x) }</style>\
             <p>ok</p>",
        );
        assert_eq!(cleaned, "<p>ok</p>");
    }

    #[test]
    fn javascript_and_data_urls_are_not_kept() {
        let cleaned = sanitized(
            "<a href=\"javascript:alert(1)\">j</a>\
             <a href=\"java&#x09;script:alert(1)\">t</a>\
             <img src=\"data:image/svg+xml;base64,PHN2Zz4=\">",
        );
        assert!(!cleaned.contains("javascript"));
        assert!(!cleaned.contains("data:"), "data: is not an allowed scheme");
        assert!(cleaned.contains("<a rel=\"noopener noreferrer\">j</a>"));
    }

    #[test]
    fn remote_sub_resources_are_blocked_and_reported() {
        let result = sanitize_html(
            "<p>hello</p>\
             <img src=\"https://tracker.example/open.gif\" width=\"1\" height=\"1\">\
             <img src=\"//cdn.example/logo.png\" alt=\"logo\">\
             <table background=\"https://tracker.example/bg.png\"><tr><td>x</td></tr></table>",
        );
        assert_eq!(
            result.html,
            "<p>hello</p><img height=\"1\" width=\"1\"><img alt=\"logo\">\
             <table><tbody><tr><td>x</td></tr></tbody></table>"
        );
        assert!(result.remote_content_blocked);
        // `background` is not an allowed attribute on `table`, so the allow-list
        // already dropped it before the remote filter ran: two counted blocks.
        assert_eq!(result.blocked_remote_count, 2);
        assert!(!result.html.contains("https://"));
        assert!(!result.html.contains("//cdn.example"));
    }

    #[test]
    fn local_and_link_urls_still_work() {
        let result = sanitize_html(
            "<img src=\"cid:logo@example\"><a href=\"https://example.com/doc\">doc</a>\
             <a href=\"mailto:ann@example.com\">mail</a>",
        );
        assert_eq!(
            result.html,
            "<img src=\"cid:logo@example\">\
             <a href=\"https://example.com/doc\" rel=\"noopener noreferrer\">doc</a>\
             <a href=\"mailto:ann@example.com\" rel=\"noopener noreferrer\">mail</a>"
        );
        assert!(
            !result.remote_content_blocked,
            "a link is not a remote sub-resource"
        );
    }

    #[test]
    fn allowed_policy_keeps_remote_images() {
        let result = sanitize_html_with(
            "<img src=\"https://cdn.example/logo.png\">",
            RemoteContent::Allow,
        );
        assert_eq!(result.html, "<img src=\"https://cdn.example/logo.png\">");
        assert!(!result.remote_content_blocked);
        assert_eq!(result.blocked_remote_count, 0);
    }

    #[test]
    fn style_attributes_and_comments_are_dropped() {
        let cleaned = sanitized("<!-- comment --><div style=\"color:red\">x</div>");
        assert_eq!(cleaned, "<div>x</div>");
    }

    /// The "after" half of the AC-M1-10 evidence: the hostile fixture in
    /// `fixtures/hostile.html` loses every executable construct.
    #[test]
    fn hostile_fixture_loses_every_executable_construct() {
        let raw = include_str!("fixtures/hostile.html");
        let result = sanitize_html(raw);
        let lower = result.html.to_ascii_lowercase();

        for forbidden in [
            "<script",
            "<iframe",
            "<object",
            "<embed",
            "<svg",
            "<style",
            "onload",
            "onclick",
            "onerror",
            "javascript:",
            "data:",
            "https://tracker",
            "https://evil",
            "https://exfil",
            "https://css-tracker",
        ] {
            assert!(
                !lower.contains(forbidden),
                "sanitised body still contains {forbidden:?}: {}",
                result.html
            );
        }

        assert!(result.html.contains("<p>正文第一段</p>"));
        assert!(result.html.contains("src=\"cid:logo@example.com\""));
        assert!(
            result
                .html
                .contains("<a href=\"https://example.com/doc\" rel=\"noopener noreferrer\">")
        );
        assert!(result.remote_content_blocked);
        // The tracking image is counted; `iframe`/`embed` carry a remote `src`
        // too and are counted before the element is dropped wholesale.
        assert!(result.blocked_remote_count >= 1);
    }

    #[test]
    fn plain_text_body_is_untouched_and_not_flagged() {
        let result = sanitize_html("<p>你好，世界</p>");
        assert_eq!(result.html, "<p>你好，世界</p>");
        assert!(!result.remote_content_blocked);
        assert_eq!(result.blocked_remote_count, 0);
        assert!(!result.is_empty());
    }
}
