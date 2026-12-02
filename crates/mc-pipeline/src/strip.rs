//! HTML stripping, quote removal and signature detection.
//!
//! Only the text layer: the input is a body an adapter already decoded from
//! MIME, so this module never parses MIME. The goal is that the model sees only
//! what this round of the thread actually said, not the quoted history it would
//! otherwise re-extract as duplicate tasks.
//!
//! Ported from the v1.1 reference (`packages/core/src/pipeline/strip.ts`)
//! without a regex dependency: the patterns are short, line-oriented and
//! spelled out below, each pinned by a test.

/// Chinese header labels that start a quoted history block.
const CHINESE_HEADER_LABELS: [&str; 7] = [
    "发件人",
    "发送时间",
    "日期",
    "时间",
    "收件人",
    "抄送",
    "主题",
];

/// English header labels that start a quoted history block.
const ENGLISH_HEADER_LABELS: [&str; 6] = ["from", "sent", "date", "to", "cc", "subject"];

/// Labels inside a `-----Original Message-----` style separator.
const SEPARATOR_LABELS: [&str; 6] = [
    "original message",
    "forwarded message",
    "原始邮件",
    "邮件原文",
    "转发邮件",
    "邮件原件",
];

/// Tags whose closing form ends a text line.
const BLOCK_TAGS: [&str; 12] = [
    "p", "div", "tr", "li", "h1", "h2", "h3", "h4", "h5", "h6", "table", "section",
];

/// Tags whose whole subtree is not text.
const NOISE_TAGS: [&str; 3] = ["script", "style", "head"];

/// Device signature tails that mark the rest of the body as a signature.
const DEVICE_SIGNATURES: [&str; 4] = [
    "sent from my iphone",
    "sent from my ipad",
    "sent from my android",
    "sent from my mobile",
];

/// Chinese device signature prefixes (`发自我的` + one of these).
const CHINESE_DEVICE_SIGNATURES: [&str; 6] = ["iphone", "ipad", "android", "华为", "小米", "手机"];

/// A tag found in an HTML document.
struct TagAt<'a> {
    /// Byte index of `<`.
    start: usize,
    /// Byte index just past the closing `>`.
    end: usize,
    /// Local tag name, as written.
    name: &'a str,
    /// Whether this is a closing tag (`</name>`).
    closing: bool,
}

/// Find the next tag at or after `from`; `None` when no complete tag is left.
fn next_tag(haystack: &str, from: usize) -> Option<TagAt<'_>> {
    let bytes = haystack.as_bytes();
    let mut start = from;
    while start < bytes.len() && bytes[start] != b'<' {
        start += 1;
    }
    if start >= bytes.len() {
        return None;
    }
    let close = haystack[start..].find('>')? + start;
    let mut cursor = start + 1;
    while cursor < close && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    let closing = bytes[cursor] == b'/';
    if closing {
        cursor += 1;
        while cursor < close && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
    }
    let name_start = cursor;
    while cursor < close && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'-') {
        cursor += 1;
    }
    Some(TagAt {
        start,
        end: close + 1,
        name: &haystack[name_start..cursor],
        closing,
    })
}

/// Find the closing tag of `name` at or after `from`.
fn find_closing_tag<'a>(haystack: &'a str, from: usize, name: &str) -> Option<TagAt<'a>> {
    let mut cursor = from;
    while let Some(tag) = next_tag(haystack, cursor) {
        if tag.closing && tag.name.eq_ignore_ascii_case(name) {
            return Some(tag);
        }
        cursor = tag.end;
    }
    None
}

/// Whether the body looks like HTML (the reference heuristic).
#[must_use]
pub fn looks_like_html(input: &str) -> bool {
    let mut cursor = 0;
    while let Some(tag) = next_tag(input, cursor) {
        let lower = tag.name.to_ascii_lowercase();
        if !tag.closing
            && matches!(
                lower.as_str(),
                "blockquote" | "div" | "p" | "br" | "html" | "body" | "table"
            )
        {
            return true;
        }
        cursor = tag.end;
    }
    false
}

/// Remove `<blockquote>` blocks (nested included); a truncated HTML body is cut
/// at its first unclosed blockquote.
#[must_use]
pub fn strip_html_blockquotes(html: &str) -> String {
    let mut output = html.to_owned();
    for _ in 0..8 {
        let Some(open) = find_opening_tag(&output, "blockquote") else {
            return output;
        };
        let Some(close) = find_closing_tag(&output, open.end, "blockquote") else {
            // Truncated markup: everything from the unclosed quote on goes.
            output.truncate(open.start);
            return output;
        };
        let mut next = String::with_capacity(output.len());
        next.push_str(&output[..open.start]);
        next.push('\n');
        next.push_str(&output[close.end..]);
        output = next;
    }
    // Eight rounds were not enough: cut at the first remaining quote.
    if let Some(open) = find_opening_tag(&output, "blockquote") {
        output.truncate(open.start);
    }
    output
}

/// Find the first opening (non-closing) `name` tag.
fn find_opening_tag<'a>(haystack: &'a str, name: &str) -> Option<TagAt<'a>> {
    let mut cursor = 0;
    while let Some(tag) = next_tag(haystack, cursor) {
        if !tag.closing && tag.name.eq_ignore_ascii_case(name) {
            return Some(tag);
        }
        cursor = tag.end;
    }
    None
}

/// HTML → plain text: block tags become newlines, `<li>` becomes a bullet,
/// noise subtrees and the remaining tags disappear, entities are decoded.
#[must_use]
pub fn html_to_text(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let mut cursor = 0;
    while let Some(tag) = next_tag(html, cursor) {
        output.push_str(&html[cursor..tag.start]);
        let lower = tag.name.to_ascii_lowercase();
        if !tag.closing && NOISE_TAGS.contains(&lower.as_str()) {
            match find_closing_tag(html, tag.end, &lower) {
                Some(close) => {
                    cursor = close.end;
                    continue;
                }
                None => {
                    cursor = html.len();
                    continue;
                }
            }
        }
        if lower == "br" {
            output.push('\n');
        } else if lower == "li" && !tag.closing {
            output.push_str("\n• ");
        } else if tag.closing && BLOCK_TAGS.contains(&lower.as_str()) {
            output.push('\n');
        }
        cursor = tag.end;
    }
    output.push_str(&html[cursor..]);
    normalize_blank_lines(decode_entities(&output).trim())
}

/// Strip quoted history: HTML blockquotes, `>` lines, reply headers, original
/// message separators and quoted header blocks.
#[must_use]
pub fn strip_quoted(input: &str) -> String {
    let text = if looks_like_html(input) {
        html_to_text(&strip_html_blockquotes(input))
    } else {
        input.to_owned()
    };
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let kept = match find_quote_start(&lines) {
        Some(index) => &lines[..index],
        None => &lines[..],
    };
    let unquoted: Vec<&str> = kept
        .iter()
        .copied()
        .filter(|line| !line.trim_start().starts_with('>'))
        .collect();
    normalize_blank_lines(&unquoted.join("\n"))
        .trim()
        .to_owned()
}

/// Index of the first line that starts a quoted block.
fn find_quote_start(lines: &[&str]) -> Option<usize> {
    for (index, line) in lines.iter().enumerate() {
        if is_separator(line) || is_reply_header(line) {
            return Some(index);
        }
    }
    find_header_block_start(lines)
}

/// `-----Original Message-----`, `===原始邮件===`, `_____` / `-----` rules.
fn is_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.chars().all(|character| character == '_') && trimmed.chars().count() >= 10 {
        return true;
    }
    if trimmed.chars().all(|character| character == '-') && trimmed.chars().count() >= 5 {
        return true;
    }
    if wrapped_separator(trimmed, '-', 2) || wrapped_separator(trimmed, '=', 3) {
        return true;
    }
    false
}

/// A label wrapped by a run of `delimiter` on both sides.
fn wrapped_separator(trimmed: &str, delimiter: char, min: usize) -> bool {
    let leading = trimmed.chars().take_while(|c| *c == delimiter).count();
    if leading < min {
        return false;
    }
    let rest = &trimmed[leading..];
    let body = rest.trim_start_matches(' ');
    let lower = body.to_ascii_lowercase();
    for label in SEPARATOR_LABELS {
        if let Some(after) = lower.strip_prefix(label) {
            let after = after.trim_start_matches(' ');
            let trailing = after.chars().take_while(|c| *c == delimiter).count();
            if trailing >= min && after.chars().count() == trailing {
                return true;
            }
        }
    }
    false
}

/// `On ... wrote:` and `在/于 ... 写道：` reply headers.
fn is_reply_header(line: &str) -> bool {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("wrote:")
        && let Some(rest) = lower.strip_prefix("on")
        && rest.starts_with(|c: char| !c.is_alphanumeric() && c != '_')
        && trimmed.chars().count() <= 410
    {
        return true;
    }
    for (prefix, limit) in [("在", 404usize), ("于", 204)] {
        if trimmed.starts_with(prefix)
            && (trimmed.ends_with("写道：") || trimmed.ends_with("写道:"))
            && trimmed.chars().count() <= limit
        {
            return true;
        }
    }
    false
}

/// A quoted header block: at least two different labels within eight lines.
fn find_header_block_start(lines: &[&str]) -> Option<usize> {
    let headers: Vec<(usize, String)> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| header_label_of(line).map(|label| (index, label)))
        .collect();
    for pair in headers.windows(2) {
        let (first, first_label) = &pair[0];
        let (second, second_label) = &pair[1];
        if second - first <= 8 && first_label != second_label {
            return Some(*first);
        }
    }
    None
}

/// The recognized header label of a `Label: value` line, lowercased.
fn header_label_of(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let colon = trimmed.find([':', '：'])?;
    let label = trimmed[..colon].trim_end();
    if label.is_empty() || label.chars().count() > 8 || label.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = label.to_lowercase();
    (CHINESE_HEADER_LABELS.contains(&lower.as_str())
        || ENGLISH_HEADER_LABELS.contains(&lower.as_str()))
    .then_some(lower)
}

/// Strip the trailing `-- ` / device signature block.
///
/// Only cuts when the tail looks like a signature: a `--` followed by a large
/// body is a section separator, not a signature.
#[must_use]
pub fn strip_signature(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut cut_at: Option<usize> = None;
    for (index, line) in lines.iter().enumerate() {
        if line.trim() == "--" || is_device_signature(line) {
            cut_at = Some(index);
        }
    }
    let Some(cut) = cut_at else {
        return input.trim().to_owned();
    };
    let before = lines[..cut].join("\n").trim_end().to_owned();
    let after = lines[cut + 1..]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .count();
    if after <= 15 && !before.trim().is_empty() {
        before
    } else {
        input.trim().to_owned()
    }
}

/// `Sent from my iPhone` / `发自我的手机` tails.
fn is_device_signature(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    if DEVICE_SIGNATURES.iter().any(|tail| lower.starts_with(tail)) {
        return true;
    }
    lower.strip_prefix("发自我的").is_some_and(|rest| {
        CHINESE_DEVICE_SIGNATURES
            .iter()
            .any(|tail| rest.starts_with(tail))
    })
}

/// Pipeline entry: strip quoted history and the signature.
#[must_use]
pub fn clean_body(input: &str) -> String {
    strip_signature(&strip_quoted(input)).trim().to_owned()
}

/// Collapse runs of blank lines and strip trailing spaces, like the reference.
fn normalize_blank_lines(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            output.push('\n');
        }
        output.push_str(line.trim_end_matches([' ', '\t']));
    }
    while output.contains("\n\n\n") {
        output = output.replace("\n\n\n", "\n\n");
    }
    output.trim_start_matches('\n').to_owned()
}

/// Decode the named and numeric entities that appear in mail HTML.
fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'&'
            && let Some(offset) = input[index + 1..].find(';')
        {
            let end = index + 1 + offset;
            let body = &input[index + 1..end];
            if !body.is_empty()
                && body.len() <= 12
                && let Some(decoded) = decode_entity_body(body)
            {
                output.push_str(&decoded);
                index = end + 1;
                continue;
            }
        }
        let character = input[index..].chars().next().expect("index is a boundary");
        output.push(character);
        index += character.len_utf8();
    }
    output
}

/// One entity body (`amp`, `#x41`, `#65`); `None` keeps the literal text.
fn decode_entity_body(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix("#x") {
        return u32::from_str_radix(hex, 16)
            .ok()
            .and_then(char::from_u32)
            .map(String::from);
    }
    if let Some(decimal) = lower.strip_prefix('#') {
        return decimal
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(String::from);
    }
    let decoded = match lower.as_str() {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" | "ensp" | "emsp" => " ",
        "middot" => "·",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "laquo" => "«",
        "raquo" => "»",
        _ => return None,
    };
    Some(decoded.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_english_reply_header_cuts_the_rest() {
        let body = [
            "新内容第一行",
            "新内容第二行",
            "",
            "On Tue, Nov 4, 2025 at 10:00 AM Li <li@example.com> wrote:",
            "> 旧引用内容",
        ]
        .join("\n");
        assert_eq!(strip_quoted(&body), "新内容第一行\n新内容第二行");
    }

    #[test]
    fn original_message_separator_cuts_the_rest() {
        let body = "请查收。\n\n-----Original Message-----\nFrom: Li\n旧正文";
        assert_eq!(strip_quoted(body), "请查收。");
    }

    #[test]
    fn quote_lines_are_dropped_but_body_lines_kept() {
        let body = "保留这行\n> 引用一\n> 引用二\n再保留这行";
        assert_eq!(strip_quoted(body), "保留这行\n再保留这行");
    }

    #[test]
    fn chinese_reply_header_cuts_the_rest() {
        let body = [
            "请看附件。",
            "",
            "在 2025年11月3日 10:00，李四 <li@example.com> 写道：",
            "> 报价单一",
        ]
        .join("\n");
        assert_eq!(strip_quoted(&body), "请看附件。");
    }

    #[test]
    fn chinese_header_block_is_treated_as_a_quote() {
        let body = [
            "第一行正文",
            "第二行正文",
            "",
            "发件人: 李四",
            "发送时间: 2025年11月3日 10:00",
            "收件人: 张三",
            "主题: Re: Q3 报告",
            "",
            "之前邮件的内容",
        ]
        .join("\n");
        assert_eq!(strip_quoted(&body), "第一行正文\n第二行正文");
    }

    #[test]
    fn html_blockquotes_are_removed_and_tags_become_text() {
        let html = "<html><body><p>请在周五前提交报告。</p><blockquote><p>最早的邮件正文</p></blockquote><p>署名</p></body></html>";
        let stripped = strip_quoted(html);
        assert!(stripped.contains("请在周五前提交报告。"), "{stripped}");
        assert!(!stripped.contains("最早的邮件正文"), "{stripped}");
        assert!(!stripped.contains("<p>"), "{stripped}");
    }

    #[test]
    fn plain_paragraphs_are_not_treated_as_a_quote() {
        let body = "第一段\n\n第二段\n\n第三段";
        assert_eq!(strip_quoted(body), "第一段\n\n第二段\n\n第三段");
    }

    #[test]
    fn signature_block_is_removed() {
        let body = "正文内容\n\n-- \n李四\n高级工程师\n13800000000";
        assert_eq!(strip_signature(body), "正文内容");
    }

    #[test]
    fn device_signature_tail_is_removed() {
        let body = "正文内容\n\nSent from my iPhone";
        assert_eq!(strip_signature(body), "正文内容");
        let chinese = "正文内容\n\n发自我的华为手机";
        assert_eq!(strip_signature(chinese), "正文内容");
    }

    #[test]
    fn a_separator_with_a_large_body_after_it_is_not_a_signature() {
        let mut parts = vec!["第一段".to_owned(), "--".to_owned()];
        for index in 0..20 {
            parts.push(format!("第 {} 段", index + 3));
        }
        let body = parts.join("\n");
        assert_eq!(strip_signature(&body), body);
    }

    #[test]
    fn clean_body_combines_quote_and_signature_stripping() {
        let body = [
            "张三，请周五下班前把 Q3 报告发给我。",
            "",
            "谢谢",
            "-- ",
            "李四",
            "",
            "On Mon, Nov 3, 2025 Li wrote:",
            "> 上一轮内容",
        ]
        .join("\n");
        assert_eq!(
            clean_body(&body),
            "张三，请周五下班前把 Q3 报告发给我。\n\n谢谢"
        );
    }

    #[test]
    fn html_helpers_cover_entities_list_items_and_noise() {
        assert!(looks_like_html("<p>hi</p>"));
        assert!(!looks_like_html("plain text <with> angle brackets"));
        let html = "<style>p{color:red}</style><ul><li>甲</li><li>乙</li></ul><p>a &amp; b &nbsp; c &#20320;&#x597d;</p>";
        let text = html_to_text(html);
        assert!(!text.contains("color"), "{text}");
        assert!(text.contains("• 甲"), "{text}");
        assert!(text.contains("• 乙"), "{text}");
        assert!(text.contains("a & b"), "{text}");
        assert!(text.contains("你好"), "{text}");
    }

    #[test]
    fn truncated_blockquote_is_cut_at_the_opening_tag() {
        let html = "<p>正文</p><blockquote><p>未闭合的引用";
        let stripped = strip_quoted(html);
        assert!(stripped.contains("正文"));
        assert!(!stripped.contains("未闭合的引用"), "{stripped}");
    }
}
