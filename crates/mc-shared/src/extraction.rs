//! Extraction status and result contracts for AI field extraction.
//!
//! Ported 1:1 from `packages/shared/src/extraction.ts` (FROZEN CONTRACT): the
//! **only** shape an LLM is allowed to return.
//!
//! Design points that must not be "simplified" away:
//! - `owner` is required: separating "assigned to me" from "assigned to
//!   somebody else" and from "everyone" is the core product distinction.
//! - `time_phrase` is the literal phrase; the model must NOT do date
//!   arithmetic — resolution happens deterministically in `pipeline/time.rs`.
//! - `evidence_quote` must be verbatim so every TODO is auditable.
//! - `no_tasks = true` means "read the mail, nothing actionable"; a parse
//!   failure is a different outcome and must not be collapsed into it.

use serde::{Deserialize, Serialize};

use crate::domain::{TaskKind, TaskOwner};

/// At most this many items per email (`items` array cap in the schema).
pub const EXTRACTION_MAX_ITEMS: usize = 12;

/// Minimum `title` length (characters).
pub const EXTRACTION_TITLE_MIN_CHARS: usize = 2;

/// Maximum `title` length (characters).
pub const EXTRACTION_TITLE_MAX_CHARS: usize = 160;

/// Maximum `detail` length (characters).
pub const EXTRACTION_DETAIL_MAX_CHARS: usize = 1200;

/// Maximum `ownerName` length (characters).
pub const EXTRACTION_OWNER_NAME_MAX_CHARS: usize = 80;

/// Maximum `timePhrase` length (characters).
pub const EXTRACTION_TIME_PHRASE_MAX_CHARS: usize = 120;

/// Minimum `evidenceQuote` length (characters).
pub const EXTRACTION_EVIDENCE_QUOTE_MIN_CHARS: usize = 2;

/// Maximum `evidenceQuote` length (characters).
pub const EXTRACTION_EVIDENCE_QUOTE_MAX_CHARS: usize = 400;

/// One extracted TODO item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionItem {
    /// One-line description of what has to be done, imperative.
    pub title: String,
    /// Optional supporting detail; omitted when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// me = explicitly asked of the user; other = asked of somebody else;
    /// unassigned = nobody named; everyone = addressed to all.
    pub owner: TaskOwner,
    /// Name of the responsible person when `owner = other`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// action = plain to-do; deadline = hard due date; window = a time range.
    pub kind: TaskKind,
    /// Literal time phrase from the source, quoted verbatim (never converted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_phrase: Option<String>,
    /// Verbatim sentence from the source that justifies this item.
    pub evidence_quote: String,
    /// Model confidence, 0..=1.
    pub confidence: f64,
}

/// The complete LLM answer for one email.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionResult {
    /// Extracted items, at most [`EXTRACTION_MAX_ITEMS`].
    pub items: Vec<ExtractionItem>,
    /// Set when the model saw nothing actionable — distinct from a parse failure.
    #[serde(default)]
    pub no_tasks: bool,
}

/// Repair prompt sent back when the first response fails schema validation.
pub const REPAIR_INSTRUCTION: &str = "上一次输出未通过 JSON Schema 校验。只返回符合 schema 的 JSON 对象，不要 markdown 代码块，不要解释。";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn result_uses_the_frozen_owner_kind_and_nullish_shapes() {
        let result = ExtractionResult {
            items: vec![ExtractionItem {
                title: "周五前提交周报".into(),
                detail: None,
                owner: TaskOwner::Me,
                owner_name: None,
                kind: TaskKind::Deadline,
                time_phrase: Some("周五下班前".into()),
                evidence_quote: "请在周五下班前提交周报".into(),
                confidence: 0.9,
            }],
            no_tasks: false,
        };
        let value = serde_json::to_value(&result).expect("serializes");
        assert_eq!(value["noTasks"], json!(false));
        let item = &value["items"][0];
        assert_eq!(item["owner"], json!("me"));
        assert_eq!(item["kind"], json!("deadline"));
        assert_eq!(item["timePhrase"], json!("周五下班前"));
        assert_eq!(item["confidence"], json!(0.9));
        for skipped in ["detail", "ownerName"] {
            assert!(item.get(skipped).is_none(), "`{skipped}` must be omitted");
        }
    }

    #[test]
    fn an_empty_result_defaults_to_zero_items_and_no_tasks_false() {
        let result = ExtractionResult::default();
        assert!(result.items.is_empty());
        assert!(!result.no_tasks);
        assert_eq!(
            serde_json::to_value(&result).expect("serializes"),
            json!({ "items": [], "noTasks": false })
        );
    }

    #[test]
    fn a_missing_no_tasks_flag_is_tolerated() {
        let parsed: ExtractionResult =
            serde_json::from_value(json!({ "items": [] })).expect("parses");
        assert!(!parsed.no_tasks);
        let null_detail: ExtractionItem = serde_json::from_value(json!({
            "title": "回信",
            "detail": null,
            "owner": "other",
            "ownerName": "李四",
            "kind": "action",
            "timePhrase": null,
            "evidenceQuote": "让李四回信",
            "confidence": 0.5
        }))
        .expect("nullish fields parse");
        assert_eq!(null_detail.detail, None);
        assert_eq!(null_detail.time_phrase, None);
        assert_eq!(null_detail.owner, TaskOwner::Other);
    }

    #[test]
    fn enums_outside_the_schema_are_rejected() {
        let base = json!({
            "title": "回信",
            "owner": "nobody",
            "kind": "action",
            "evidenceQuote": "让李四回信",
            "confidence": 0.5
        });
        assert!(serde_json::from_value::<ExtractionItem>(base).is_err());
    }

    #[test]
    fn repair_instruction_is_the_frozen_text() {
        assert!(REPAIR_INSTRUCTION.contains("JSON Schema"));
        assert!(REPAIR_INSTRUCTION.contains("不要 markdown 代码块"));
        assert!(!REPAIR_INSTRUCTION.is_empty());
    }

    #[test]
    fn serialized_item_has_no_unknown_keys() {
        let item = ExtractionItem {
            title: "回信".into(),
            detail: Some("给李四".into()),
            owner: TaskOwner::Other,
            owner_name: Some("李四".into()),
            kind: TaskKind::Action,
            time_phrase: None,
            evidence_quote: "让李四回信".into(),
            confidence: 0.5,
        };
        let value: Value = serde_json::to_value(&item).expect("serializes");
        let object = value.as_object().expect("is an object");
        for key in object.keys() {
            assert!(
                [
                    "title",
                    "detail",
                    "owner",
                    "ownerName",
                    "kind",
                    "timePhrase",
                    "evidenceQuote",
                    "confidence"
                ]
                .contains(&key.as_str()),
                "unexpected key `{key}`"
            );
        }
    }
}
