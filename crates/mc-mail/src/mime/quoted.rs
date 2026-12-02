//! Quoted-history and signature stripping for already-decoded bodies.
//!
//! The goal is that a downstream reader (the broadcast classifier, the LLM
//! extractor) sees only what the current sender wrote, not the previous rounds
//! quoted underneath it. Ported from the v1.1 behaviour reference
//! (`packages/core/src/pipeline/strip.ts`); it works on text and does not parse
//! MIME.
//!
//! Order matters: sanitise and convert HTML to text first (or use
//! [`strip_quoted`], which converts), then strip.

use mail_parser::html_to_text;

/// Chinese "replying to" header labels.
const CHINESE_HEADER_LABELS: [&str; 7] = [
    "发件人",
    "发送时间",
    "日期",
    "时间",
    "收件人",
    "抄送",
    "主题",
];

/// English "replying to" header labels.
const ENGLISH_HEADER_LABELS: [&str; 6] = ["from", "sent", "date", "to", "cc", "subject"];

/// Separator markers that introduce a forwarded / original message.
const SEPARATOR_MARKERS: [&str; 5] = [
    "original message",
    "forwarded message",
    "原始邮件",
    "邮件原文",
    "转发邮件",
];

/// Reply-header length cap, so a paragraph that merely contains the markers is
/// not mistaken for a quote boundary.
const REPLY_HEADER_MAX_CHARS: usize = 420;

/// Whether a body looks like HTML rather than plain text.
#[must_use]
pub fn looks_like_html(input: &str) -> bool {
    [
        "<blockquote",
        "<div",
        "<p",
        "<br",
        "<html",
        "<body",
        "<table",
    ]
    .iter()
    .any(|tag| contains_ascii_case_insensitive(input, tag))
}

/// Remove every `<blockquote>` block (nested ones included) from HTML.
///
/// An unclosed `<blockquote>` drops everything from the opening tag to the end,
/// matching what a browser would have rendered as quoted history.
#[must_use]
pub fn strip_html_blockquotes(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;
    let mut depth = 0usize;
    let mut keep_from = 0usize;

    loop {
        let open = find_ascii_case_insensitive(bytes, cursor, b"<blockquote")
            .filter(|&index| tag_name_boundary(bytes, index + 11));
        let close = find_ascii_case_insensitive(bytes, cursor, b"</blockquote")
            .filter(|&index| tag_name_boundary(bytes, index + 12));
        let is_open = match (open, close) {
            (Some(open), Some(close)) => open < close,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if is_open {
            let Some(open) = open else { break };
            if depth == 0 {
                out.push_str(&html[keep_from..open]);
            }
            depth += 1;
            cursor = open + 11;
        } else {
            let Some(close) = close else { break };
            depth = depth.saturating_sub(1);
            let end = bytes[close..]
                .iter()
                .position(|&byte| byte == b'>')
                .map_or(bytes.len(), |offset| close + offset + 1);
            cursor = end;
            if depth == 0 {
                keep_from = end;
            }
        }
        if cursor >= bytes.len() {
            break;
        }
    }

    if depth == 0 {
        out.push_str(&html[keep_from..]);
    }
    out
}

/// Strip quoted history from plain text: `>` blocks, reply headers
/// (`On … wrote:` / `在 … 写道：`), original-message separators and quoted
/// header blocks.
#[must_use]
pub fn strip_quoted_text(text: &str) -> String {
    let normalized = normalize_newlines(text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let kept = match find_quote_start(&lines) {
        Some(index) => lines[..index].to_vec(),
        None => lines,
    };
    let unquoted: Vec<&str> = kept
        .into_iter()
        .filter(|line| !line.trim_start().starts_with('>'))
        .collect();
    normalize_blank_lines(&unquoted.join("\n"))
}

/// Strip a trailing signature block (`-- ` / device signature).
///
/// Only cuts when little text follows the marker: a lone `--` inside a long
/// body is a separator, not a signature.
#[must_use]
pub fn strip_signature(text: &str) -> String {
    let normalized = normalize_newlines(text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut cut_at = None;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == "--" || is_device_signature(trimmed) {
            cut_at = Some(index);
        }
    }
    let Some(cut_at) = cut_at else {
        return text.trim().to_owned();
    };
    let before = lines[..cut_at].join("\n");
    let before = before.trim_end();
    let after_lines = lines[cut_at + 1..]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .count();
    if after_lines <= 15 && !before.is_empty() {
        before.to_owned()
    } else {
        text.trim().to_owned()
    }
}

/// Strip quoted history and the signature from a body of either flavour.
#[must_use]
pub fn strip_quoted(input: &str) -> String {
    let text = if looks_like_html(input) {
        html_to_text(&strip_html_blockquotes(input))
    } else {
        input.to_owned()
    };
    strip_quoted_text(&text)
}

/// The pipeline entry point: quoted history and signature both removed.
#[must_use]
pub fn clean_body(input: &str) -> String {
    strip_signature(&strip_quoted(input))
}

/// Index of the first line that starts quoted history, if any.
fn find_quote_start(lines: &[&str]) -> Option<usize> {
    for (index, line) in lines.iter().enumerate() {
        if is_separator(line) || is_reply_header(line) {
            return Some(index);
        }
    }
    find_header_block_start(lines)
}

/// A separated "original message" block, or a bare rule line.
fn is_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.len() >= 5 && trimmed.chars().all(|ch| ch == '-') {
        return true;
    }
    if trimmed.len() >= 10 && trimmed.chars().all(|ch| ch == '_') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let decorated = trimmed.starts_with("---") || trimmed.starts_with("===");
    decorated
        && SEPARATOR_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
}

/// `On … wrote:` / `在 … 写道：` — the reply header a mail client writes.
fn is_reply_header(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.chars().count() > REPLY_HEADER_MAX_CHARS {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("on ") && lower.ends_with("wrote:") {
        return true;
    }
    trimmed.contains("写道：") || trimmed.contains("写道:")
}

/// Two quoted header labels close together mark a quoted header block.
fn find_header_block_start(lines: &[&str]) -> Option<usize> {
    let header_lines: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| header_label_of(line).is_some())
        .map(|(index, _)| index)
        .collect();
    for pair in header_lines.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        if second - first <= 8 {
            return Some(first);
        }
    }
    None
}

/// The quoted-header label a line carries, if any.
fn header_label_of(line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    let (label, _rest) = trimmed
        .split_once(':')
        .or_else(|| trimmed.split_once('：'))?;
    let label = label.trim().to_ascii_lowercase();
    CHINESE_HEADER_LABELS
        .iter()
        .chain(ENGLISH_HEADER_LABELS.iter())
        .find(|candidate| **candidate == label)
        .copied()
}

/// "Sent from my iPhone" style tails.
fn is_device_signature(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.starts_with("sent from my ") {
        return ["iphone", "ipad", "android", "mobile"]
            .iter()
            .any(|device| lower.contains(device));
    }
    line.starts_with("发自我的")
}

/// Normalise CRLF / CR line endings to LF.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Collapse runs of blank lines and trim the tail.
fn normalize_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0usize;
    for line in text.split('\n') {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run > 2 {
                continue;
            }
            out.push('\n');
        } else {
            blank_run = 0;
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out.trim_end().to_owned()
}

/// ASCII-case-insensitive substring search over UTF-8 bytes.
fn find_ascii_case_insensitive(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let start = from.min(haystack.len());
    if needle.is_empty() || haystack.len().saturating_sub(start) < needle.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|offset| start + offset)
}

/// Whether a tag name ends at `index` (whitespace, `>` or `/`).
fn tag_name_boundary(bytes: &[u8], index: usize) -> bool {
    match bytes.get(index) {
        None => true,
        Some(&byte) => byte.is_ascii_whitespace() || byte == b'>' || byte == b'/',
    }
}

/// ASCII-case-insensitive `contains` for a `&str` needle.
fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    find_ascii_case_insensitive(haystack.as_bytes(), 0, needle.as_bytes()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_reply_header_is_cut() {
        let body = "请把合同发我。\n\nOn Mon, Jan 5, 2026 at 10:00 AM Ann <ann@example.com> wrote:\n> 之前的邮件\n";
        assert_eq!(strip_quoted_text(body), "请把合同发我。");
    }

    #[test]
    fn chinese_reply_header_is_cut() {
        let body = "收到，我周五前给结论。\n在 2026年1月5日 10:00，张三 <zhang@example.com> 写道：\n> 旧内容\n";
        assert_eq!(strip_quoted_text(body), "收到，我周五前给结论。");
    }

    #[test]
    fn original_message_separators_and_headers_are_cut() {
        for body in [
            "结论：通过。\n-----Original Message-----\nFrom: Ann\n",
            "结论：通过。\n---------- 原始邮件 ----------\n发件人: Ann\n",
            "结论：通过。\n发件人: Ann\n发送时间: 2026年1月5日\n主题: 合同\n",
        ] {
            assert_eq!(strip_quoted_text(body), "结论：通过。", "cut: {body:?}");
        }
    }

    #[test]
    fn bare_greater_than_lines_are_removed() {
        let body = "第一行\n> 引用一\n第二行\n> 引用二\n";
        assert_eq!(strip_quoted_text(body), "第一行\n第二行");
    }

    #[test]
    fn a_plain_body_survives_untouched() {
        let body = "你好\r\n\r\n附件是本周的进度。\r\n";
        assert_eq!(strip_quoted_text(body), "你好\n\n附件是本周的进度。");
    }

    #[test]
    fn signature_block_is_cut_only_at_the_tail() {
        let body = "谢谢！\n\n-- \n张三\n产品部\n";
        assert_eq!(strip_signature(body), "谢谢！");

        let device = "好的，明天见。\n\nSent from my iPhone";
        assert_eq!(strip_signature(device), "好的，明天见。");

        // A long body after `--` means it was a separator, not a signature.
        let long = format!("正文\n\n--\n{}", "后续段落\n".repeat(20));
        assert!(strip_signature(&long).contains("后续段落"));
    }

    #[test]
    fn html_blockquotes_are_stripped_with_nesting() {
        let html = "<p>新内容</p><blockquote><p>旧</p><blockquote><p>更旧</p></blockquote></blockquote><p>尾</p>";
        assert_eq!(strip_html_blockquotes(html), "<p>新内容</p><p>尾</p>");
    }

    #[test]
    fn unclosed_blockquote_drops_the_rest() {
        let html = "<p>新内容</p><blockquote>旧内容";
        assert_eq!(strip_html_blockquotes(html), "<p>新内容</p>");
    }

    #[test]
    fn html_bodies_are_converted_before_stripping() {
        let html = "<div>新内容</div><blockquote><div>旧内容</div></blockquote>";
        assert_eq!(strip_quoted(html), "新内容");
    }

    #[test]
    fn clean_body_strips_both_layers() {
        let body = "确认收到，辛苦了。\n\n-- \n张三\n\nOn Tue, Jan 6, 2026 Ann <ann@example.com> wrote:\n> 旧\n";
        assert_eq!(clean_body(body), "确认收到，辛苦了。");
    }

    #[test]
    fn a_date_like_body_line_is_not_a_quote_header() {
        let body = "date: 明天上午十点\n地点：三楼会议室";
        assert_eq!(
            strip_quoted_text(body),
            "date: 明天上午十点\n地点：三楼会议室"
        );
    }
}
