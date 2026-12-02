//! MIME parsing, threading helpers and HTML sanitisation.
//!
//! The module is the parse boundary between bytes coming off a protocol and
//! the owned values the rest of the system reasons about:
//!
//! - [`parse`] turns a raw RFC 5322 message into a [`ParsedMessage`] — decoded
//!   bodies, decoded subject, allow-listed headers and decoded attachment bytes;
//! - [`thread`] normalises `Message-ID` / `In-Reply-To` / `References` and
//!   answers "which message does this one reply to";
//! - [`sanitize`] runs the ammonia allow-list over an HTML body (AC-M1-10) and
//!   reports whether remote content was blocked;
//! - [`quoted`] drops quoted history and signatures from a decoded body;
//! - [`headers`] is the header allow-list itself.
//!
//! Nothing in this module opens a socket, follows a URL or executes content:
//! parsing is pure, sanitisation drops what it does not know, and attachments
//! are inert bytes.
//!
//! ```
//! use mc_mail::mime::{parse_message, sanitize_html};
//!
//! let raw = b"From: Ann <ann@example.com>\r\nSubject: Hi\r\n\r\nHello\r\n";
//! let parsed = parse_message(raw).expect("a parseable message");
//! assert_eq!(parsed.subject, "Hi");
//!
//! let body = sanitize_html("<p>ok</p><script>evil()</script>");
//! assert_eq!(body.html, "<p>ok</p>");
//! ```

pub mod headers;
pub mod parse;
pub mod quoted;
pub mod sanitize;
pub mod thread;

pub use headers::{ALLOWED_HEADERS, is_allowed_header, normalize_header_value, pick_headers};
pub use parse::{ParsedAttachment, ParsedMessage, parse_message, parse_reply_to};
pub use quoted::{
    clean_body, strip_html_blockquotes, strip_quoted, strip_quoted_text, strip_signature,
};
pub use sanitize::{RemoteContent, SanitizedHtml, sanitize_html, sanitize_html_with};
pub use thread::{ThreadRefs, normalize_message_id, parse_reference_list, stable_message_id};
