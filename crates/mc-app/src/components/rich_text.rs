//! Display-only projection of sanitized email HTML into native text widgets.

use crate::themes::render::text;
use iced::{Element, Length};

use crate::theme;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct BodyText {
    pub main: String,
    pub quoted: String,
}

impl BodyText {
    pub fn plain(input: &str) -> Self {
        let mut body = Self::default();
        let mut history = false;
        for line in input.lines() {
            let trimmed = line.trim_start();
            history |= trimmed == "---------- Forwarded message ---------"
                || trimmed == "---------- 转发邮件 ---------";
            let destination = if history || trimmed.starts_with('>') {
                &mut body.quoted
            } else {
                &mut body.main
            };
            destination.push_str(line);
            destination.push('\n');
        }
        body.finish()
    }

    /// Projects a subset of HTML structure. Tag attributes never enter the result.
    pub fn html(mut input: &str) -> Self {
        let mut body = Self::default();
        let mut quote_depth = 0_usize;
        let mut hidden = None;
        while let Some(at) = input.find('<') {
            let (before, rest) = input.split_at(at);
            let destination = if quote_depth == 0 {
                &mut body.main
            } else {
                &mut body.quoted
            };
            if hidden.is_none() {
                append_text(destination, before);
            }
            input = rest;
            if let Some(comment) = input.strip_prefix("<!--") {
                input = comment.split_once("-->").map_or("", |(_, tail)| tail);
                continue;
            }
            let Some((tag, tail)) = scan_tag(input) else {
                if hidden.is_none() {
                    destination.push('<');
                }
                input = &input[1..];
                continue;
            };
            input = tail;
            let closing = tag.starts_with('/');
            let name = tag
                .trim_start_matches('/')
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if let Some(blocked) = &hidden {
                if closing && &name == blocked {
                    hidden = None;
                }
                continue;
            }
            match name.as_str() {
                "script" | "style" | "iframe" | "object" | "svg" | "head" | "template"
                | "noscript" => {
                    if !closing {
                        hidden = Some(name);
                    }
                }
                "blockquote" => {
                    newline(destination);
                    quote_depth = if closing {
                        quote_depth.saturating_sub(1)
                    } else {
                        quote_depth + 1
                    };
                }
                "p" | "div" | "pre" | "section" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                | "br" | "hr" | "tr" | "ul" | "ol" => newline(destination),
                "td" | "th" if closing => destination.push(' '),
                "li" if !closing => {
                    newline(destination);
                    destination.push_str("• ");
                }
                "li" => newline(destination),
                _ => {}
            }
        }
        if hidden.is_none() {
            let destination = if quote_depth == 0 {
                &mut body.main
            } else {
                &mut body.quoted
            };
            append_text(destination, input);
        }
        body.finish()
    }

    fn finish(mut self) -> Self {
        self.main = self.main.trim().to_owned();
        self.quoted = self.quoted.trim().to_owned();
        self
    }
}

/// Scans tag boundaries without interpreting URLs or attribute values.
fn scan_tag(input: &str) -> Option<(&str, &str)> {
    let rest = input.strip_prefix('<')?;
    let initial = rest.strip_prefix('/').unwrap_or(rest).as_bytes().first()?;
    if !initial.is_ascii_alphabetic() && *initial != b'!' && *initial != b'?' {
        return None;
    }
    let mut quote = None;
    for (index, ch) in rest.char_indices() {
        match (quote, ch) {
            (Some(open), close) if open == close => quote = None,
            (None, '\'' | '"') => quote = Some(ch),
            (None, '>') => return Some((&rest[..index], &rest[index + 1..])),
            (None, '<') => return None,
            _ => {}
        }
    }
    // An unclosed tag-like tail is discarded. Scanning it again at each
    // embedded `<` would make a long malformed attribute quadratic.
    Some((rest, ""))
}

fn newline(text: &mut String) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
}

fn append_text(output: &mut String, input: &str) {
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '&' {
            let mut entity = String::new();
            while let Some(next) = chars
                .peek()
                .copied()
                .filter(|next| next.is_ascii_alphanumeric() || *next == '#')
            {
                if entity.len() == 32 {
                    break;
                }
                entity.push(next);
                chars.next();
            }
            if chars.peek() == Some(&';')
                && let Some(decoded) = decode_entity(&entity)
            {
                chars.next();
                output.push(decoded);
            } else {
                output.push('&');
                output.push_str(&entity);
            }
        } else if ch.is_ascii_whitespace() {
            if !output.is_empty() && !output.ends_with([' ', '\n']) {
                output.push(' ');
            }
        } else {
            output.push(ch);
        }
    }
}

fn decode_entity(entity: &str) -> Option<char> {
    let named = match entity {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "copy" => '©',
        _ => {
            let numeric = entity.strip_prefix('#')?;
            let code = match numeric.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => numeric.parse().ok()?,
            };
            return char::from_u32(code).filter(|character| !character.is_control());
        }
    };
    Some(named)
}

pub fn view<'a, M: 'a>(content: &'a str, quoted: bool) -> Element<'a, M> {
    text(content)
        .size(theme::text_size(14.0))
        .line_height(1.65)
        .width(Length::Fill)
        .color(if quoted {
            theme::tokens().text_muted
        } else {
            theme::tokens().text
        })
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_active_elements_and_attributes_and_keeps_text_in_display_order() {
        let result = BodyText::html(concat!(
            "<p onclick='evil()'>你好 &amp; hello</p><script>steal()</script>",
            "<img src='https://example.invalid/pixel?x=>'><iframe>hidden</iframe>",
            "<style>hidden</style><svg><text>hidden</text></svg>",
            "<a href='javascript:evil()'>Open</a><br>&#x4e2d; &lt;img&gt;",
            "<blockquote>Old <blockquote>Older</blockquote></blockquote>",
        ));
        assert_eq!(result.main, "你好 & hello\nOpen\n中 <img>");
        assert_eq!(result.quoted, "Old \nOlder");
    }

    #[test]
    fn keeps_inline_plain_replies_while_collapsing_quoted_lines() {
        let body = BodyText::plain("Reply one\n> question\nReply two\n> another question\n");
        assert_eq!(body.main, "Reply one\nReply two");
        assert_eq!(body.quoted, "> question\n> another question");
    }
}
