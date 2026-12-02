//! The header allow-list: what the pipeline is allowed to reason about.
//!
//! `RawEmail.headers` is a contract (`mc_shared::domain::RawEmail`), and the
//! broadcast classifier only needs RFC 2369 / RFC 2919 / RFC 3834 plus
//! `Precedence`. Every other header is dropped here, at the parse boundary, so
//! an unfiltered header block never reaches storage or a model. Ported from the
//! v1.1 behaviour reference (`packages/core/src/mail/headers.ts`).

use std::collections::BTreeMap;

/// Headers kept on a parsed message, in the reference order.
pub const ALLOWED_HEADERS: [&str; 10] = [
    "list-id",
    "list-unsubscribe",
    "list-post",
    "precedence",
    "auto-submitted",
    "return-path",
    "message-id",
    "in-reply-to",
    "references",
    "reply-to",
];

/// Whether a header name (any case) survives the allow-list.
#[must_use]
pub fn is_allowed_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    ALLOWED_HEADERS.contains(&lower.as_str())
}

/// Collapse a folded header value (RFC 5322 FWS) onto a single line.
#[must_use]
pub fn normalize_header_value(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keep only allow-listed headers: lower-case keys, folded values on one line,
/// empty values dropped.
#[must_use]
pub fn pick_headers<I, N, V>(source: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (N, V)>,
    N: AsRef<str>,
    V: AsRef<str>,
{
    let mut picked = BTreeMap::new();
    for (name, value) in source {
        let key = name.as_ref().trim().to_ascii_lowercase();
        if !is_allowed_header(&key) {
            continue;
        }
        let text = normalize_header_value(value.as_ref());
        if text.is_empty() {
            continue;
        }
        picked.insert(key, text);
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_list_is_case_insensitive() {
        assert!(is_allowed_header("List-Id"));
        assert!(is_allowed_header("  REFERENCES  "));
        assert!(!is_allowed_header("x-spam-status"));
        assert!(!is_allowed_header(""));
    }

    #[test]
    fn folded_values_collapse_to_one_line() {
        assert_eq!(
            normalize_header_value(" Foo\r\n\t<foo.example> "),
            "Foo <foo.example>"
        );
        assert_eq!(normalize_header_value("   \r\n  "), "");
    }

    #[test]
    fn only_allowed_headers_survive() {
        let picked = pick_headers([
            ("List-Id", "Announce <announce.example>"),
            ("X-Unfiltered", "secret"),
            ("Precedence", " bulk\n\t\tlist "),
            ("Return-Path", "   "),
        ]);
        assert_eq!(picked.len(), 2);
        assert_eq!(
            picked.get("list-id").map(String::as_str),
            Some("Announce <announce.example>")
        );
        assert_eq!(
            picked.get("precedence").map(String::as_str),
            Some("bulk list")
        );
        assert!(!picked.contains_key("x-unfiltered"));
        assert!(
            !picked.contains_key("return-path"),
            "empty value is dropped"
        );
    }
}
