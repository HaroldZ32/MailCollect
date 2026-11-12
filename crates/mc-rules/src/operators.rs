//! Field-leaf operator semantics: the frozen comparison table (AC-M1-12).
//!
//! [`evaluate`] answers one validated [`FieldLeaf`] for one message. The
//! vocabulary is frozen in `mc_shared::rules` (21 fields, 27 operators, and
//! `RuleField::allowed_ops` decides which pair is legal); this module owns the
//! *meaning* of each operator:
//!
//! * **strings** (`equals`, `notEquals`, `contains`, `notContains`,
//!   `wholeWord`, `startsWith`, `endsWith`, `in`, `exists`, `notExists`) compare
//!   through [`crate::normalize::normalize_text`]: NFKC, case folding, and
//!   whitespace collapsing. Multi-candidate fields (`from`, `to`, `cc`, ...)
//!   use ANY semantics for positive operators and ALL for negative ones:
//!   `notEquals` is true only when no candidate equals the value.
//! * **numbers** (`gt`, `lt`, `gte`, `lte`) are true when *any* candidate
//!   number satisfies the comparison (attachment size, recipient counts).
//! * **booleans** (`isTrue`, `isFalse`) compare the flag.
//! * **dates** (`before`, `after`, `between`, `on`, `on_or_after`,
//!   `on_or_before`, `today`, `last_n_days`, `this_week`, `next_week`,
//!   `this_month`) are delegated to [`crate::date`] with the message's resolved
//!   instant (sent/`Date` header by default, received when `which` says so).
//!
//! Missing-field rule: a leaf whose field is absent or empty is `false` for
//! every value comparison, **including** `notEquals`/`notContains`/`isFalse`;
//! only `notExists` is true. Consequently `NOT(missing leaf)` is true in the
//! tree layer without the leaf inventing an empty value (C3).
//!
//! A malformed leaf (operator not allowed for the field, missing or wrong value
//! shape, invalid date literal) is a typed [`OperatorError`], never a silent
//! `false`: the parser rejects such leaves at the boundary, and a hand-edited
//! database still gets a diagnosable error.
//!
//! This layer evaluates exactly one leaf, pure and side-effect free, inspecting
//! every candidate (a later candidate can always turn a match on). Tree
//! aggregation, semantic leaves and multi-rule/tag collection — including the
//! "no short-circuit" requirement — belong to [`crate::eval`] and
//! [`crate::classify`], which must call this function once per field leaf.

use std::collections::BTreeSet;

use mc_shared::rules::{FieldLeaf, RuleField, RuleFieldKind, RuleOperator, RuleValue};

use crate::date::{self, DateContext, DateError};
use crate::fields::{self, FieldContext, RuleEmail};
use crate::normalize::{matches_whole_word, normalize_text};

/// Everything leaf evaluation needs besides the leaf and the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorContext {
    /// Field extraction context (the user's own addresses for `iAmInTo`).
    pub fields: FieldContext,
    /// Clock and profile timezone for date operators.
    pub date: DateContext,
}

impl OperatorContext {
    /// Builds the context from the user's addresses and a frozen clock.
    #[must_use]
    pub fn new(fields: FieldContext, date: DateContext) -> Self {
        Self { fields, date }
    }
}

/// Why a field leaf could not be evaluated.
///
/// Every variant is a *rule* defect (a validated tree never hits it), never a
/// message defect: a missing or invalid message field is `false`, not an error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OperatorError {
    /// The field does not accept this operator (e.g. `subject` `gt`).
    #[error("field `{field}` does not support operator `{operator}`")]
    UnsupportedOperator {
        /// The field being compared.
        field: RuleField,
        /// The rejected operator.
        operator: RuleOperator,
    },
    /// A valued operator was stored without its value.
    #[error("operator `{operator}` needs {expected}")]
    MissingValue {
        /// The operator that lacks its value.
        operator: RuleOperator,
        /// Human-readable expected shape.
        expected: &'static str,
    },
    /// The stored value has the wrong shape for the operator.
    #[error("operator `{operator}` needs {expected}, found {found}")]
    WrongValue {
        /// The operator whose value is wrong.
        operator: RuleOperator,
        /// Human-readable expected shape.
        expected: &'static str,
        /// The shape actually stored.
        found: &'static str,
    },
    /// A valueless operator was stored with a value (frozen parser rules).
    #[error("operator `{operator}` does not accept a value")]
    UnexpectedValue {
        /// The operator that takes no value.
        operator: RuleOperator,
    },
    /// The date layer rejected the leaf or could not cut the boundary.
    #[error(transparent)]
    Date(#[from] DateError),
}

/// Evaluates one field leaf for one message.
///
/// # Errors
///
/// Returns [`OperatorError::UnsupportedOperator`] when the operator is not in
/// the field's frozen set, [`OperatorError::MissingValue`]/
/// [`OperatorError::WrongValue`] for a malformed stored value,
/// [`OperatorError::UnexpectedValue`] for a value on a valueless operator, and
/// [`OperatorError::Date`] when the date layer rejects a date literal.
pub fn evaluate(
    leaf: &FieldLeaf,
    email: &RuleEmail,
    context: &OperatorContext,
) -> Result<bool, OperatorError> {
    let field = leaf.field;
    let operator = leaf.op;
    if !field.allowed_ops().contains(&operator) {
        return Err(OperatorError::UnsupportedOperator { field, operator });
    }

    // `exists` / `notExists` are about presence, not about a value.
    if matches!(operator, RuleOperator::Exists | RuleOperator::NotExists) {
        reject_value(operator, leaf.value.as_ref())?;
        let present = fields::extract(field, leaf.which, email, &context.fields).is_present();
        return Ok(if operator == RuleOperator::Exists {
            present
        } else {
            !present
        });
    }

    match field.kind() {
        RuleFieldKind::Date => {
            // The date layer validates the leaf shape first, so a malformed
            // rule reports its typed error even when the message has no date.
            let candidate = fields::extract(field, leaf.which, email, &context.fields).instant();
            Ok(date::evaluate(
                operator,
                leaf.value.as_ref(),
                candidate,
                &context.date,
            )?)
        }
        RuleFieldKind::String | RuleFieldKind::Number | RuleFieldKind::Boolean => {
            let value = fields::extract(field, leaf.which, email, &context.fields);
            if !value.is_present() {
                // Missing/empty: every value comparison is false (C3).
                return Ok(false);
            }
            match field.kind() {
                RuleFieldKind::String => {
                    evaluate_string(field, operator, value.text(), leaf.value.as_ref())
                }
                RuleFieldKind::Number => {
                    evaluate_number(field, operator, value.numbers(), leaf.value.as_ref())
                }
                RuleFieldKind::Boolean => evaluate_boolean(
                    field,
                    operator,
                    value.boolean().unwrap_or(false),
                    leaf.value.as_ref(),
                ),
                RuleFieldKind::Date => Ok(false),
            }
        }
    }
}

/// Evaluates every leaf without short-circuiting.
///
/// Each leaf is independent and pure, and the result list is positional: a
/// `false` or an error for one leaf never stops the next one. This is the
/// "多标签不短路" property at the leaf layer — the rule/classification layer
/// (`crate::eval`, `crate::classify`) must evaluate every rule's leaves, so a
/// matching rule or tag can never suppress another one.
pub fn evaluate_all<'a>(
    leaves: impl IntoIterator<Item = &'a FieldLeaf>,
    email: &RuleEmail,
    context: &OperatorContext,
) -> Vec<Result<bool, OperatorError>> {
    leaves
        .into_iter()
        .map(|leaf| evaluate(leaf, email, context))
        .collect()
}

/// Rejects a value on a valueless operator (frozen parser rules).
fn reject_value(operator: RuleOperator, value: Option<&RuleValue>) -> Result<(), OperatorError> {
    match value {
        Some(_) => Err(OperatorError::UnexpectedValue { operator }),
        None => Ok(()),
    }
}

/// The stored value's JSON shape, for error messages.
fn value_shape(value: &RuleValue) -> &'static str {
    match value {
        RuleValue::String(_) => "a string",
        RuleValue::Number(_) => "a number",
        RuleValue::Bool(_) => "a boolean",
        RuleValue::StringList(_) => "a string list",
        RuleValue::DateRange(_) => "a date range",
    }
}

/// Extracts the string value, reporting missing/wrong shapes as typed errors.
fn string_value(operator: RuleOperator, value: Option<&RuleValue>) -> Result<&str, OperatorError> {
    match value {
        None => Err(OperatorError::MissingValue {
            operator,
            expected: "a string",
        }),
        Some(RuleValue::String(text)) => Ok(text),
        Some(other) => Err(OperatorError::WrongValue {
            operator,
            expected: "a string",
            found: value_shape(other),
        }),
    }
}

/// String operators over a multi-candidate field.
///
/// Positive operators use ANY semantics (one candidate is enough); negative
/// ones use ALL (`notEquals` is true only when no candidate matches). Both the
/// candidates and the literal are normalized first, and an empty literal never
/// matches `contains`/`startsWith`/`endsWith`/`wholeWord` (v1.1 reference).
fn evaluate_string(
    field: RuleField,
    operator: RuleOperator,
    candidates: &[String],
    value: Option<&RuleValue>,
) -> Result<bool, OperatorError> {
    if operator == RuleOperator::In {
        let Some(RuleValue::StringList(items)) = value else {
            return Err(match value {
                None => OperatorError::MissingValue {
                    operator,
                    expected: "a list of strings",
                },
                Some(other) => OperatorError::WrongValue {
                    operator,
                    expected: "a list of strings",
                    found: value_shape(other),
                },
            });
        };
        let needles: BTreeSet<String> = items
            .iter()
            .map(|item| normalize_text(item))
            .filter(|item| !item.is_empty())
            .collect();
        return Ok(candidates
            .iter()
            .any(|candidate| needles.contains(&normalize_text(candidate))));
    }

    let needle = normalize_text(string_value(operator, value)?);
    let normalized = |candidate: &str| normalize_text(candidate);
    match operator {
        RuleOperator::Equals => Ok(candidates
            .iter()
            .any(|candidate| normalized(candidate) == needle)),
        RuleOperator::NotEquals => Ok(!candidates
            .iter()
            .any(|candidate| normalized(candidate) == needle)),
        RuleOperator::Contains => Ok(!needle.is_empty()
            && candidates
                .iter()
                .any(|candidate| normalized(candidate).contains(&needle))),
        RuleOperator::NotContains => Ok(needle.is_empty()
            || !candidates
                .iter()
                .any(|candidate| normalized(candidate).contains(&needle))),
        RuleOperator::WholeWord => Ok(candidates
            .iter()
            .any(|candidate| matches_whole_word(candidate, &needle))),
        RuleOperator::StartsWith => Ok(!needle.is_empty()
            && candidates
                .iter()
                .any(|candidate| normalized(candidate).starts_with(&needle))),
        RuleOperator::EndsWith => Ok(!needle.is_empty()
            && candidates
                .iter()
                .any(|candidate| normalized(candidate).ends_with(&needle))),
        _ => Err(OperatorError::UnsupportedOperator { field, operator }),
    }
}

/// Numeric operators: true when ANY candidate number satisfies the comparison.
fn evaluate_number(
    field: RuleField,
    operator: RuleOperator,
    candidates: &[f64],
    value: Option<&RuleValue>,
) -> Result<bool, OperatorError> {
    let target = match value {
        None => {
            return Err(OperatorError::MissingValue {
                operator,
                expected: "a number",
            });
        }
        Some(RuleValue::Number(number)) => number.as_f64().ok_or(OperatorError::WrongValue {
            operator,
            expected: "a finite number",
            found: "a non-finite number",
        })?,
        Some(other) => {
            return Err(OperatorError::WrongValue {
                operator,
                expected: "a number",
                found: value_shape(other),
            });
        }
    };
    let compare: fn(f64, f64) -> bool = match operator {
        RuleOperator::Gt => |candidate, target| candidate > target,
        RuleOperator::Lt => |candidate, target| candidate < target,
        RuleOperator::Gte => |candidate, target| candidate >= target,
        RuleOperator::Lte => |candidate, target| candidate <= target,
        _ => {
            return Err(OperatorError::UnsupportedOperator { field, operator });
        }
    };
    Ok(candidates
        .iter()
        .any(|candidate| compare(*candidate, target)))
}

/// Boolean operators are valueless: `isTrue` mirrors the flag, `isFalse`
/// negates it.
fn evaluate_boolean(
    field: RuleField,
    operator: RuleOperator,
    flag: bool,
    value: Option<&RuleValue>,
) -> Result<bool, OperatorError> {
    reject_value(operator, value)?;
    match operator {
        RuleOperator::IsTrue => Ok(flag),
        RuleOperator::IsFalse => Ok(!flag),
        _ => Err(OperatorError::UnsupportedOperator { field, operator }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use chrono::{TimeZone, Utc};
    use chrono_tz::Tz;
    use serde_json::Number;

    use crate::date::DateError;
    use crate::fields::{FieldContext, RuleAttachment, RuleEmail};
    use mc_shared::rules::{DateBasis, DateRange, RuleValue};

    const SENT: &str = "2026-11-12T09:00:00Z";

    fn context() -> OperatorContext {
        OperatorContext::new(
            FieldContext::new(vec!["me@example.com".to_owned()]),
            DateContext::new(
                Utc.with_ymd_and_hms(2026, 11, 12, 12, 0, 0)
                    .single()
                    .expect("valid clock"),
                Tz::UTC,
            ),
        )
    }

    fn fixture(sent_at: &str) -> RuleEmail {
        let mut headers = BTreeMap::new();
        headers.insert("List-Id".to_owned(), "news.example.com".to_owned());
        headers.insert("Precedence".to_owned(), "bulk".to_owned());
        headers.insert("Auto-Submitted".to_owned(), "auto-generated".to_owned());
        RuleEmail {
            account_id: "acc-1".to_owned(),
            from_name: Some("Alice".to_owned()),
            from_email: "no-reply@notifications.example.com".to_owned(),
            to: vec![
                "Me <me@example.com>".to_owned(),
                "bob@example.com".to_owned(),
            ],
            cc: vec!["carol@example.com".to_owned()],
            subject: "Quarterly report".to_owned(),
            body_text: "请在本周五前提交项目计划".to_owned(),
            sent_at: sent_at.to_owned(),
            received_at: Some("2026-11-12T09:05:00Z".to_owned()),
            headers,
            has_attachments: Some(true),
            attachments: Some(vec![
                RuleAttachment {
                    filename: "report.pdf".to_owned(),
                    mime_type: "application/pdf".to_owned(),
                    size: 2_000,
                },
                RuleAttachment {
                    filename: "logo.png".to_owned(),
                    mime_type: "image/png".to_owned(),
                    size: 10,
                },
            ]),
            is_read: Some(false),
            folder: Some("INBOX".to_owned()),
            account: Some("Work".to_owned()),
        }
    }

    fn blank() -> RuleEmail {
        RuleEmail {
            account_id: String::new(),
            sent_at: String::new(),
            ..RuleEmail::default()
        }
    }

    fn leaf(field: RuleField, op: RuleOperator, value: Option<RuleValue>) -> FieldLeaf {
        FieldLeaf {
            field,
            op,
            value,
            which: None,
        }
    }

    fn evaluate_ok(
        field: RuleField,
        op: RuleOperator,
        value: Option<RuleValue>,
        email: &RuleEmail,
    ) -> bool {
        evaluate(&leaf(field, op, value), email, &context()).expect("valid leaf")
    }

    /// One "should match" case per (field, allowed operator) pair, proving the
    /// whole frozen vocabulary (AC-M1-12: 每字段×操作符至少一条).
    #[test]
    fn every_field_and_allowed_operator_pair_has_a_passing_case() {
        let ctx = context();
        let base = fixture(SENT);
        let mut cases = 0_usize;

        for field in RuleField::ALL {
            for operator in field.allowed_ops().iter().copied() {
                let (email, value, expected) = match field.kind() {
                    RuleFieldKind::String => {
                        let record = fields::extract(field, None, &base, &ctx.fields);
                        let first = record
                            .text()
                            .first()
                            .cloned()
                            .expect("fixture keeps every string field");
                        let value = match operator {
                            RuleOperator::Exists => None,
                            RuleOperator::NotExists => None,
                            RuleOperator::In => Some(RuleValue::StringList(vec![
                                first.clone(),
                                "zzz-absent".to_owned(),
                            ])),
                            RuleOperator::NotEquals | RuleOperator::NotContains => {
                                Some(RuleValue::String("zzz-absent-value".to_owned()))
                            }
                            _ => Some(RuleValue::String(first)),
                        };
                        let expected = !matches!(operator, RuleOperator::NotExists);
                        (base.clone(), value, expected)
                    }
                    RuleFieldKind::Number => {
                        let value = match operator {
                            RuleOperator::Exists | RuleOperator::NotExists => None,
                            RuleOperator::Gt | RuleOperator::Gte => {
                                Some(RuleValue::Number(Number::from(0_u64)))
                            }
                            RuleOperator::Lt | RuleOperator::Lte => {
                                Some(RuleValue::Number(Number::from(10_000_u64)))
                            }
                            _ => unreachable!("number operator set"),
                        };
                        let expected = !matches!(operator, RuleOperator::NotExists);
                        (base.clone(), value, expected)
                    }
                    RuleFieldKind::Boolean => {
                        let flag = fields::extract(field, None, &base, &ctx.fields)
                            .boolean()
                            .expect("fixture keeps every boolean field");
                        let expected = match operator {
                            RuleOperator::IsTrue => flag,
                            RuleOperator::IsFalse => !flag,
                            RuleOperator::Exists => true,
                            RuleOperator::NotExists => false,
                            _ => unreachable!("boolean operator set"),
                        };
                        (base.clone(), None, expected)
                    }
                    RuleFieldKind::Date => {
                        let (sent_at, value, expected) = date_case(operator);
                        (fixture(sent_at), value, expected)
                    }
                };
                let outcome = evaluate(&leaf(field, operator, value), &email, &ctx)
                    .expect("matrix leaf is valid");
                assert_eq!(outcome, expected, "{field} with `{operator}`");
                cases += 1;
            }
        }
        assert_eq!(
            cases, 173,
            "12x10 string + 4x6 number + 4x4 boolean + 13 date cases"
        );
    }

    /// A "should match" date case: the send stamp and literal each operator
    /// needs, with today fixed at 2026-11-12 (a Thursday).
    fn date_case(operator: RuleOperator) -> (&'static str, Option<RuleValue>, bool) {
        let string = |value: &str| Some(RuleValue::String(value.to_owned()));
        match operator {
            RuleOperator::Exists => (SENT, None, true),
            RuleOperator::NotExists => (SENT, None, false),
            RuleOperator::Before => (SENT, string("2026-11-13"), true),
            RuleOperator::After => (SENT, string("2026-11-11"), true),
            RuleOperator::On => (SENT, string("2026-11-12"), true),
            RuleOperator::OnOrAfter => (SENT, string("2026-11-12"), true),
            RuleOperator::OnOrBefore => (SENT, string("2026-11-12"), true),
            RuleOperator::Between => (
                SENT,
                Some(RuleValue::DateRange(DateRange {
                    from: "2026-11-11".to_owned(),
                    to: "2026-11-12".to_owned(),
                })),
                true,
            ),
            RuleOperator::Today => (SENT, None, true),
            RuleOperator::LastNDays => (SENT, Some(RuleValue::Number(Number::from(1_u64))), true),
            RuleOperator::ThisWeek => (SENT, None, true),
            RuleOperator::NextWeek => ("2026-11-17T09:00:00Z", None, true),
            RuleOperator::ThisMonth => (SENT, None, true),
            _ => unreachable!("date operator set"),
        }
    }

    #[test]
    fn missing_fields_are_false_even_for_negative_operators() {
        let ctx = context();
        let email = blank();

        for field in [
            RuleField::From,
            RuleField::To,
            RuleField::Cc,
            RuleField::Subject,
            RuleField::Body,
            RuleField::ListId,
            RuleField::Precedence,
            RuleField::AutoSubmitted,
            RuleField::AttachmentName,
            RuleField::AttachmentMime,
            RuleField::Folder,
        ] {
            for operator in [
                RuleOperator::Equals,
                RuleOperator::NotEquals,
                RuleOperator::Contains,
                RuleOperator::NotContains,
                RuleOperator::WholeWord,
                RuleOperator::StartsWith,
                RuleOperator::EndsWith,
                RuleOperator::In,
            ] {
                let value = if operator == RuleOperator::In {
                    Some(RuleValue::StringList(vec!["x".to_owned()]))
                } else {
                    Some(RuleValue::String("x".to_owned()))
                };
                assert!(
                    !evaluate(&leaf(field, operator, value), &email, &ctx).expect("valid leaf"),
                    "a missing field must not satisfy `{operator}` on `{field}`"
                );
            }
            assert!(
                !evaluate(&leaf(field, RuleOperator::Exists, None), &email, &ctx).expect("valid"),
                "exists is false when missing"
            );
            assert!(
                evaluate(&leaf(field, RuleOperator::NotExists, None), &email, &ctx).expect("valid"),
                "notExists is the one true answer for a missing field"
            );
        }

        // Date: missing or invalid is false, and never "today".
        for operator in [
            RuleOperator::Before,
            RuleOperator::After,
            RuleOperator::On,
            RuleOperator::Today,
            RuleOperator::ThisWeek,
            RuleOperator::ThisMonth,
        ] {
            let value = match operator {
                RuleOperator::Before | RuleOperator::After | RuleOperator::On => {
                    Some(RuleValue::String("2026-11-12".to_owned()))
                }
                _ => None,
            };
            assert!(
                !evaluate(&leaf(RuleField::Date, operator, value), &email, &ctx).expect("valid"),
                "a missing date is false for `{operator}`"
            );
        }
        assert!(
            evaluate(
                &leaf(RuleField::Date, RuleOperator::NotExists, None),
                &email,
                &ctx
            )
            .expect("valid"),
            "notExists is true for a missing date"
        );

        // Attachment size and flags: missing is false for value comparisons.
        assert!(
            !evaluate(
                &leaf(
                    RuleField::AttachmentSize,
                    RuleOperator::Gt,
                    Some(RuleValue::Number(Number::from(0_u64)))
                ),
                &email,
                &ctx
            )
            .expect("valid")
        );
        for field in [
            RuleField::HasAttachments,
            RuleField::IsRead,
            RuleField::FromIsNoReply,
        ] {
            assert!(
                !evaluate(&leaf(field, RuleOperator::IsTrue, None), &email, &ctx).expect("valid"),
                "a missing boolean is false for isTrue on `{field}`"
            );
            assert!(
                !evaluate(&leaf(field, RuleOperator::IsFalse, None), &email, &ctx).expect("valid"),
                "a missing boolean is false for isFalse on `{field}` too"
            );
        }

        // Counts are always present: zero is a value, not a missing field.
        for field in [
            RuleField::ToCount,
            RuleField::CcCount,
            RuleField::RecipientCount,
        ] {
            assert!(
                evaluate(&leaf(field, RuleOperator::Exists, None), &email, &ctx).expect("valid")
            );
            assert!(
                evaluate(
                    &leaf(
                        field,
                        RuleOperator::Gt,
                        Some(RuleValue::Number(Number::from(-1_i64)))
                    ),
                    &email,
                    &ctx
                )
                .expect("valid"),
                "a zero count is greater than -1"
            );
        }
        // iAmInTo is defined for an empty recipient list: false, not missing.
        assert!(
            evaluate(
                &leaf(RuleField::IAmInTo, RuleOperator::IsFalse, None),
                &email,
                &ctx
            )
            .expect("valid")
        );
    }

    #[test]
    fn negative_operators_require_every_candidate_to_miss() {
        let ctx = context();
        let email = fixture(SENT);

        assert!(
            !evaluate(
                &leaf(
                    RuleField::To,
                    RuleOperator::NotEquals,
                    Some(RuleValue::String("me@example.com".to_owned()))
                ),
                &email,
                &ctx
            )
            .expect("valid"),
            "one matching candidate defeats notEquals"
        );
        assert!(
            evaluate(
                &leaf(
                    RuleField::To,
                    RuleOperator::NotEquals,
                    Some(RuleValue::String("carol@example.com".to_owned()))
                ),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            !evaluate(
                &leaf(
                    RuleField::Cc,
                    RuleOperator::NotContains,
                    Some(RuleValue::String("example.com".to_owned()))
                ),
                &email,
                &ctx
            )
            .expect("valid"),
            "the Cc address contains the domain"
        );
        assert!(
            evaluate(
                &leaf(
                    RuleField::Cc,
                    RuleOperator::NotContains,
                    Some(RuleValue::String("example.org".to_owned()))
                ),
                &email,
                &ctx
            )
            .expect("valid")
        );
        // Positive operators only need one candidate (no short-circuit on the
        // first miss): the second To address matches.
        assert!(
            evaluate(
                &leaf(
                    RuleField::To,
                    RuleOperator::Equals,
                    Some(RuleValue::String("bob@example.com".to_owned()))
                ),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            evaluate(
                &leaf(
                    RuleField::AttachmentSize,
                    RuleOperator::Gt,
                    Some(RuleValue::Number(Number::from(1_500_u64)))
                ),
                &email,
                &ctx
            )
            .expect("valid"),
            "the first attachment is small, the second is large: ANY semantics"
        );
    }

    #[test]
    fn normalization_bridges_fullwidth_case_and_cjk() {
        let mut fullwidth = fixture(SENT);
        fullwidth.subject = "Ｑｕａｒｔｅｒｌｙ　ｒｅｐｏｒｔ".to_owned();
        assert!(evaluate_ok(
            RuleField::Subject,
            RuleOperator::Equals,
            Some(RuleValue::String("quarterly report".to_owned())),
            &fullwidth
        ));
        assert!(evaluate_ok(
            RuleField::Subject,
            RuleOperator::Contains,
            Some(RuleValue::String("REPORT".to_owned())),
            &fullwidth
        ));

        let mut decomposed = fixture(SENT);
        decomposed.subject = "Cafe\u{301}".to_owned();
        assert!(evaluate_ok(
            RuleField::Subject,
            RuleOperator::Equals,
            Some(RuleValue::String("Café".to_owned())),
            &decomposed
        ));

        let mut sharp = fixture(SENT);
        sharp.subject = "Straße".to_owned();
        assert!(evaluate_ok(
            RuleField::Subject,
            RuleOperator::Equals,
            Some(RuleValue::String("STRASSE".to_owned())),
            &sharp
        ));

        let mut recipient = fixture(SENT);
        recipient.to = vec!["Bob <BOB@Example.COM>".to_owned()];
        assert!(evaluate_ok(
            RuleField::To,
            RuleOperator::Equals,
            Some(RuleValue::String("bob@example.com".to_owned())),
            &recipient
        ));

        let cjk = fixture(SENT);
        assert!(
            evaluate_ok(
                RuleField::Body,
                RuleOperator::Contains,
                Some(RuleValue::String("本周".to_owned())),
                &cjk
            ),
            "CJK matches as a substring"
        );
        assert!(evaluate_ok(
            RuleField::Body,
            RuleOperator::WholeWord,
            Some(RuleValue::String("项目计划".to_owned())),
            &cjk
        ));

        let mut lion = fixture(SENT);
        lion.subject = "Lion".to_owned();
        assert!(
            !evaluate_ok(
                RuleField::Subject,
                RuleOperator::WholeWord,
                Some(RuleValue::String("Li".to_owned())),
                &lion
            ),
            "ASCII wholeWord needs token boundaries"
        );
        lion.subject = "ask Li now".to_owned();
        assert!(evaluate_ok(
            RuleField::Subject,
            RuleOperator::WholeWord,
            Some(RuleValue::String("Li".to_owned())),
            &lion
        ));

        let mut names = fixture(SENT);
        names.subject = "张三丰".to_owned();
        assert!(evaluate_ok(
            RuleField::Subject,
            RuleOperator::WholeWord,
            Some(RuleValue::String("张三".to_owned())),
            &names
        ));
    }

    #[test]
    fn empty_literals_follow_the_frozen_reference() {
        let ctx = context();
        let email = fixture(SENT);
        let empty = Some(RuleValue::String(String::new()));

        assert!(
            !evaluate(
                &leaf(RuleField::Subject, RuleOperator::Contains, empty.clone()),
                &email,
                &ctx
            )
            .expect("valid"),
            "contains with an empty literal never matches"
        );
        assert!(
            !evaluate(
                &leaf(RuleField::Subject, RuleOperator::StartsWith, empty.clone()),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            !evaluate(
                &leaf(RuleField::Subject, RuleOperator::EndsWith, empty.clone()),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            !evaluate(
                &leaf(RuleField::Subject, RuleOperator::WholeWord, empty.clone()),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            !evaluate(
                &leaf(RuleField::Subject, RuleOperator::Equals, empty.clone()),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            evaluate(
                &leaf(RuleField::Subject, RuleOperator::NotContains, empty.clone()),
                &email,
                &ctx
            )
            .expect("valid"),
            "notContains with an empty literal is vacuously true"
        );
        assert!(
            evaluate(
                &leaf(RuleField::Subject, RuleOperator::NotEquals, empty),
                &email,
                &ctx
            )
            .expect("valid")
        );
    }

    #[test]
    fn numeric_bounds_are_strict_where_frozen() {
        let ctx = context();
        let mut email = fixture(SENT);
        email.attachments = Some(vec![RuleAttachment {
            filename: "report.pdf".to_owned(),
            mime_type: "application/pdf".to_owned(),
            size: 2_000,
        }]);
        let exact = Some(RuleValue::Number(Number::from(2_000_u64)));

        assert!(
            !evaluate(
                &leaf(RuleField::AttachmentSize, RuleOperator::Gt, exact.clone()),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            evaluate(
                &leaf(RuleField::AttachmentSize, RuleOperator::Gte, exact.clone()),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            !evaluate(
                &leaf(RuleField::AttachmentSize, RuleOperator::Lt, exact.clone()),
                &email,
                &ctx
            )
            .expect("valid")
        );
        assert!(
            evaluate(
                &leaf(RuleField::AttachmentSize, RuleOperator::Lte, exact),
                &email,
                &ctx
            )
            .expect("valid")
        );
    }

    #[test]
    fn the_date_basis_selects_sent_or_received() {
        let ctx = context();
        let mut email = fixture("2020-01-01T00:00:00Z");

        let sent_leaf = FieldLeaf {
            field: RuleField::Date,
            op: RuleOperator::On,
            value: Some(RuleValue::String("2026-11-12".to_owned())),
            which: None,
        };
        assert!(
            !evaluate(&sent_leaf, &email, &ctx).expect("valid"),
            "the default basis is the Date header"
        );

        let received_leaf = FieldLeaf {
            which: Some(DateBasis::Received),
            ..sent_leaf
        };
        assert!(
            evaluate(&received_leaf, &email, &ctx).expect("valid"),
            "received basis uses the receive stamp"
        );

        email.received_at = None;
        assert!(
            !evaluate(&received_leaf, &email, &ctx).expect("valid"),
            "a missing received stamp is false"
        );
    }

    #[test]
    fn evaluate_all_never_short_circuits() {
        let ctx = context();
        let email = fixture(SENT);
        let leaves = [
            leaf(
                RuleField::Subject,
                RuleOperator::Equals,
                Some(RuleValue::String("Quarterly report".to_owned())),
            ),
            leaf(RuleField::Subject, RuleOperator::Gt, None),
            leaf(
                RuleField::To,
                RuleOperator::Contains,
                Some(RuleValue::String("bob".to_owned())),
            ),
        ];

        let results = evaluate_all(leaves.iter(), &email, &ctx);
        assert_eq!(results.len(), 3, "every leaf is evaluated");
        assert_eq!(results[0], Ok(true));
        assert!(
            matches!(results[1], Err(OperatorError::UnsupportedOperator { .. })),
            "an error in the middle does not stop the batch"
        );
        assert_eq!(results[2], Ok(true));
    }

    #[test]
    fn malformed_leaves_are_typed_errors() {
        let ctx = context();
        let email = fixture(SENT);

        let error = evaluate(
            &leaf(
                RuleField::Subject,
                RuleOperator::Gt,
                Some(RuleValue::Number(Number::from(1_u64))),
            ),
            &email,
            &ctx,
        )
        .expect_err("subject gt is not allowed");
        assert_eq!(
            error,
            OperatorError::UnsupportedOperator {
                field: RuleField::Subject,
                operator: RuleOperator::Gt,
            }
        );

        let error = evaluate(
            &leaf(
                RuleField::Subject,
                RuleOperator::Equals,
                Some(RuleValue::Number(Number::from(1_u64))),
            ),
            &email,
            &ctx,
        )
        .expect_err("string operator with a number");
        assert!(matches!(error, OperatorError::WrongValue { .. }));

        let error = evaluate(
            &leaf(
                RuleField::Subject,
                RuleOperator::In,
                Some(RuleValue::String("x".to_owned())),
            ),
            &email,
            &ctx,
        )
        .expect_err("in needs a string list");
        assert!(matches!(error, OperatorError::WrongValue { .. }));

        let error = evaluate(
            &leaf(
                RuleField::AttachmentSize,
                RuleOperator::Gt,
                Some(RuleValue::String("1".to_owned())),
            ),
            &email,
            &ctx,
        )
        .expect_err("number operator with a string");
        assert!(matches!(error, OperatorError::WrongValue { .. }));

        let error = evaluate(
            &leaf(
                RuleField::Subject,
                RuleOperator::Exists,
                Some(RuleValue::String("x".to_owned())),
            ),
            &email,
            &ctx,
        )
        .expect_err("exists takes no value");
        assert!(matches!(error, OperatorError::UnexpectedValue { .. }));

        let error = evaluate(
            &leaf(
                RuleField::Date,
                RuleOperator::Before,
                Some(RuleValue::String("2026-13-40".to_owned())),
            ),
            &email,
            &ctx,
        )
        .expect_err("invalid date literal");
        assert!(
            matches!(error, OperatorError::Date(DateError::Literal { .. })),
            "unexpected: {error}"
        );

        // The leaf shape is validated before the message: a missing date still
        // surfaces the rule defect.
        let error = evaluate(
            &leaf(
                RuleField::Date,
                RuleOperator::Before,
                Some(RuleValue::String("2026-13-40".to_owned())),
            ),
            &blank(),
            &ctx,
        )
        .expect_err("invalid literal with a missing date");
        assert!(matches!(
            error,
            OperatorError::Date(DateError::Literal { .. })
        ));

        let error = evaluate(
            &leaf(
                RuleField::Date,
                RuleOperator::Between,
                Some(RuleValue::String("2026-11-12".to_owned())),
            ),
            &email,
            &ctx,
        )
        .expect_err("between needs a range");
        assert!(
            matches!(error, OperatorError::Date(DateError::WrongValueType { .. })),
            "unexpected: {error}"
        );

        let error = evaluate(
            &leaf(RuleField::Date, RuleOperator::Before, None),
            &email,
            &ctx,
        )
        .expect_err("before needs a value");
        assert!(matches!(
            error,
            OperatorError::Date(DateError::MissingValue { .. })
        ));

        let error = evaluate(
            &leaf(
                RuleField::Date,
                RuleOperator::Today,
                Some(RuleValue::String("2026-11-12".to_owned())),
            ),
            &email,
            &ctx,
        )
        .expect_err("today takes no value");
        assert!(matches!(
            error,
            OperatorError::Date(DateError::UnexpectedValue { .. })
        ));
    }
}
