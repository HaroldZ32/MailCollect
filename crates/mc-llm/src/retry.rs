//! Repair-retry policy for structured LLM calls.
//!
//! The port makes one initial attempt plus at most [`DEFAULT_MAX_REPAIRS`]
//! repair attempts (C3). Transport errors are NOT retried here: re-sending the
//! same request after a timeout or a 5xx has no repair value, and the caller
//! owns transport-level retry. A retry is only ever a *repair*: the failed
//! output is echoed back — capped at [`REPAIR_ECHO_LIMIT`] characters — next to
//! the frozen [`REPAIR_INSTRUCTION`].

use mc_shared::extraction::REPAIR_INSTRUCTION;

use crate::port::LlmErrorCode;

/// Repair attempts after the first validation failure (contract default: 2).
pub const DEFAULT_MAX_REPAIRS: u32 = 2;

/// Characters of the bad output echoed back into a repair prompt.
pub const REPAIR_ECHO_LIMIT: usize = 1500;

/// Total attempts for a request: one initial call plus the repair budget.
#[must_use]
pub fn attempts(max_repairs: Option<u32>) -> u32 {
    max_repairs.unwrap_or(DEFAULT_MAX_REPAIRS) + 1
}

/// Truncates by CHARACTERS, never bytes, so CJK text cannot be cut mid-codepoint.
#[must_use]
pub fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let kept: String = text.chars().take(limit).collect();
    format!("{kept}…(已截断)")
}

/// Builds the prompt for the next attempt: the original user prompt, the frozen
/// repair instruction, the failure reason and the previous output.
#[must_use]
pub fn build_repair_prompt(
    user: &str,
    bad_output: &str,
    code: LlmErrorCode,
    message: &str,
) -> String {
    let echo = if bad_output.trim().is_empty() {
        "(空响应)".to_owned()
    } else {
        truncate(bad_output.trim(), REPAIR_ECHO_LIMIT)
    };
    format!(
        "{user}\n\n{REPAIR_INSTRUCTION}\n失败原因：{} {message}\n上一次输出：\n{echo}",
        code.as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempts_count_the_initial_call_plus_the_repair_budget() {
        assert_eq!(attempts(None), 3, "default: one call + two repairs");
        assert_eq!(attempts(Some(0)), 1);
        assert_eq!(attempts(Some(5)), 6);
    }

    #[test]
    fn truncate_counts_characters_not_bytes() {
        let cjk = "邮件".repeat(3);
        assert_eq!(truncate(&cjk, 6), cjk);

        let cut = truncate(&cjk, 2);
        assert!(cut.starts_with("邮件"));
        assert!(cut.ends_with("…(已截断)"));
        assert_eq!(cut.chars().count(), 2 + "…(已截断)".chars().count());
    }

    #[test]
    fn a_blank_output_is_named_in_the_repair_prompt() {
        let prompt = build_repair_prompt(
            "请抽取",
            "   ",
            LlmErrorCode::BlankResponse,
            "模型返回空白响应",
        );
        assert!(prompt.starts_with("请抽取\n\n"));
        assert!(prompt.contains(REPAIR_INSTRUCTION));
        assert!(prompt.contains("(空响应)"));
        assert!(prompt.contains("失败原因：blank_response"));
    }

    #[test]
    fn the_bad_output_is_echoed_and_capped() {
        let bad = "x".repeat(REPAIR_ECHO_LIMIT + 100);
        let prompt = build_repair_prompt("user", &bad, LlmErrorCode::SchemaViolation, "bad");
        assert!(prompt.contains("…(已截断)"));
        assert!(!prompt.contains(&bad), "the echo is capped");
        assert!(prompt.contains("上一次输出："));
    }
}
