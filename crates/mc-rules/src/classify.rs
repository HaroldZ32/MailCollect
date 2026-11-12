//! Multi-label classification of one message against every enabled rule.
//!
//! One classification = evaluate ALL enabled rules for one email:
//!
//! * a hit tags the email and **never short-circuits** the remaining rules; the
//!   rule `order` decides evaluation/display order only, it never suppresses a
//!   match;
//! * several matching rules may point at the same category, but the email gets
//!   at most one tag per category (the first match in order);
//! * no hit means 「未分类」, a computed state that is never persisted as a tag;
//! * `enter_todo` / `broadcast` are OR-ed over every matched category, so the
//!   extraction gate (`enter_todo && !broadcast`) is decided by the categories
//!   alone;
//! * semantic leaves are collected once across rules, deduplicated, and judged
//!   in ONE round ([`mc_rules::semantic::SemanticEvaluator::evaluate_all`]); a
//!   pure field/date rule set never calls the model at all;
//! * semantic failures degrade to `false` and are reported, they never abort
//!   synchronisation or the recompute pipeline.
//!
//! Recompute is idempotent: [`apply_classification`] removes every old tag of
//! the email before adding the current set, so disabling or deleting a rule
//! makes its old tags disappear in the same pass.

use std::collections::BTreeSet;

use chrono::SecondsFormat;
use mc_shared::domain::{Category, Rule, UNCATEGORIZED_ID, UNCATEGORIZED_NAME};
use mc_shared::rules::{RuleNode, RuleTree};

use crate::ast::{RuleTreeError, normalize_semantic_expression, walk_rule_tree};
use crate::eval::{self, SemanticAnswers};
use crate::fields::RuleEmail;
use crate::operators::OperatorContext;
use crate::parse;
use crate::semantic::{SemanticEvaluator, SemanticFailure};

/// Why one rule (or its semantic leaves) could not contribute a clean verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClassificationErrorCode {
    /// The rule points at a category that does not exist.
    TargetCategoryMissing,
    /// The stored condition tree did not pass the AST boundary.
    InvalidRuleTree,
    /// A leaf was invalid for its field during evaluation.
    EvaluationError,
    /// A semantic leaf needed a model, but no evaluator was supplied.
    SemanticUnavailable,
    /// A semantic judgement failed (reported, treated as `false`).
    SemanticFailure,
}

impl ClassificationErrorCode {
    /// Stable wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TargetCategoryMissing => "target_category_missing",
            Self::InvalidRuleTree => "invalid_rule_tree",
            Self::EvaluationError => "evaluation_error",
            Self::SemanticUnavailable => "semantic_unavailable",
            Self::SemanticFailure => "semantic_failure",
        }
    }
}

/// One degraded rule/leaf, kept for diagnostics and API responses.
///
/// Messages never contain a body, a credential or a prompt; they name the rule,
/// the expression or the typed reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassificationError {
    /// Frozen code.
    pub code: ClassificationErrorCode,
    /// Rule this error belongs to, when it is rule-level.
    pub rule_id: Option<String>,
    /// Semantic expression, when the error is leaf-level.
    pub expr: Option<String>,
    /// Human-readable explanation.
    pub message: String,
}

impl ClassificationError {
    fn new(code: ClassificationErrorCode, message: String) -> Self {
        Self {
            code,
            rule_id: None,
            expr: None,
            message,
        }
    }

    fn for_rule(code: ClassificationErrorCode, rule: &Rule, message: String) -> Self {
        Self {
            rule_id: Some(rule.id.clone()),
            ..Self::new(code, message)
        }
    }
}

/// One matching rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleMatch {
    /// Rule id.
    pub rule_id: String,
    /// Rule name (display).
    pub rule_name: String,
    /// Target category id.
    pub category_id: String,
}

/// One tag the caller should persist for the email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassificationTag {
    /// Local email id.
    pub email_id: String,
    /// Category id.
    pub category_id: String,
    /// Rule that produced the tag (first match for the category).
    pub rule_id: String,
    /// ISO 8601 stamp, milliseconds, taken from the frozen evaluation clock.
    pub created_at: String,
}

/// Semantic work and outcomes of one classification round.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SemanticStats {
    /// Semantic leaf occurrences across all usable rules (repeats included).
    pub requested: usize,
    /// Unique normalised expressions (what could reach the model).
    pub unique: usize,
    /// Model calls actually made this round.
    pub calls: usize,
    /// Expressions served from the semantic cache.
    pub cache_hits: usize,
    /// Failed judgements (all treated as `false`).
    pub failures: Vec<SemanticFailure>,
}

/// Full classification outcome for one email. Pure data: nothing here writes to
/// a store; use [`apply_classification`] for that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassificationResult {
    /// Local email id.
    pub email_id: String,
    /// Matching rules in order; several rules may share a category.
    pub matches: Vec<RuleMatch>,
    /// Deduplicated tags (one per category, first matching rule wins).
    pub tags: Vec<ClassificationTag>,
    /// Distinct matched category ids in match order.
    pub category_ids: Vec<String>,
    /// Any matched category routes the email into extraction.
    pub enter_todo: bool,
    /// Any matched category is broadcast-only (reminder card, no extraction).
    pub broadcast: bool,
    /// No rule matched; 「未分类」 is computed, never persisted.
    pub uncategorized: bool,
    /// Frozen id of the computed uncategorized bucket.
    pub uncategorized_id: String,
    /// Frozen display name of the computed uncategorized bucket.
    pub uncategorized_name: String,
    /// Semantic round statistics.
    pub semantic: SemanticStats,
    /// Degraded rules/leaves; never fatal.
    pub errors: Vec<ClassificationError>,
}

/// Rules that survived validation, plus the semantic expressions they need.
///
/// Building this is the only place that parses stored trees, so a caller can
/// reuse one preparation across many emails (recompute) instead of paying for
/// validation per message.
#[derive(Debug, Clone)]
pub struct PreparedRules<'a> {
    usable: Vec<(&'a Rule, RuleTree)>,
    occurrences: Vec<String>,
    unique: Vec<String>,
    errors: Vec<ClassificationError>,
}

impl<'a> PreparedRules<'a> {
    /// Sorts the enabled rules (stable by `order`, then definition order),
    /// validates their trees and collects their semantic expressions.
    #[must_use]
    pub fn new(rules: &'a [Rule], categories: &[Category]) -> Self {
        let mut errors = Vec::new();
        let mut usable = Vec::new();
        let mut occurrences = Vec::new();

        let mut ordered: Vec<(usize, &Rule)> = rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| rule.enabled)
            .collect();
        ordered.sort_by_key(|(index, rule)| (rule.order, *index));

        for (_, rule) in ordered {
            if !categories
                .iter()
                .any(|category| category.id == rule.category_id)
            {
                errors.push(ClassificationError::for_rule(
                    ClassificationErrorCode::TargetCategoryMissing,
                    rule,
                    format!("规则「{}」指向不存在的分类 {}", rule.name, rule.category_id),
                ));
                continue;
            }
            let tree = match validate_stored_tree(rule) {
                Ok(tree) => tree,
                Err(error) => {
                    errors.push(ClassificationError::for_rule(
                        ClassificationErrorCode::InvalidRuleTree,
                        rule,
                        format!("规则「{}」条件树非法：{}", rule.name, render_issues(&error)),
                    ));
                    continue;
                }
            };
            walk_rule_tree(&tree, |node, _, _| {
                if let RuleNode::Semantic(leaf) = node {
                    let expression = normalize_semantic_expression(&leaf.expr);
                    if !expression.is_empty() {
                        occurrences.push(expression);
                    }
                }
            });
            usable.push((rule, tree));
        }

        let mut seen = BTreeSet::new();
        let mut unique = Vec::new();
        for expression in &occurrences {
            if seen.insert(expression.clone()) {
                unique.push(expression.clone());
            }
        }

        Self {
            usable,
            occurrences,
            unique,
            errors,
        }
    }

    /// Unique semantic expressions, first-occurrence order.
    #[must_use]
    pub fn unique_expressions(&self) -> &[String] {
        &self.unique
    }

    /// Every semantic leaf occurrence (repeats included).
    #[must_use]
    pub fn occurrences(&self) -> &[String] {
        &self.occurrences
    }

    /// Validation errors collected while preparing.
    #[must_use]
    pub fn errors(&self) -> &[ClassificationError] {
        &self.errors
    }

    /// Number of rules that survived validation.
    #[must_use]
    pub fn usable_rule_count(&self) -> usize {
        self.usable.len()
    }
}

/// Options for [`classify_email`].
pub struct ClassificationOptions<'a> {
    /// Field/date context (user addresses, profile timezone, frozen clock).
    pub context: &'a OperatorContext,
    /// Semantic evaluator; `None` makes semantic leaves `false` and reports
    /// `semantic_unavailable` per unique expression.
    pub semantic: Option<&'a SemanticEvaluator>,
}

/// Classifies one email, resolving semantic leaves in at most one round.
///
/// Pure field/date rule sets do not call [`SemanticEvaluator::evaluate_all`] at
/// all (`semantic.calls == 0`).
pub async fn classify_email(
    email_id: &str,
    email: &RuleEmail,
    rules: &[Rule],
    categories: &[Category],
    options: &ClassificationOptions<'_>,
) -> ClassificationResult {
    let prepared = PreparedRules::new(rules, categories);

    let outcome = resolve_semantic(&prepared, email_id, email, options.semantic).await;
    classify_prepared(
        email_id,
        email,
        categories,
        &prepared,
        options.context,
        &outcome,
    )
}

async fn resolve_semantic(
    prepared: &PreparedRules<'_>,
    email_id: &str,
    email: &RuleEmail,
    evaluator: Option<&SemanticEvaluator>,
) -> SemanticOutcome {
    let Some(evaluator) = evaluator else {
        return SemanticOutcome::unavailable();
    };
    if prepared.unique.is_empty() {
        // Pure field/date rule set: never touch the model.
        return SemanticOutcome::answered(SemanticAnswers::empty(), 0, 0, Vec::new());
    }
    let expressions: Vec<&str> = prepared.unique.iter().map(String::as_str).collect();
    let round = evaluator.evaluate_all(email_id, email, &expressions).await;
    SemanticOutcome::answered(
        SemanticAnswers::new(round.values.clone()),
        round.calls,
        round.cache_hits,
        round.failures,
    )
}

/// Classifies one email with precomputed semantic answers.
///
/// This is the deterministic core: no model is reachable from here, so it is
/// what tests, replays and the recompute path use after one semantic round.
#[must_use]
pub fn classify_with_answers(
    email_id: &str,
    email: &RuleEmail,
    rules: &[Rule],
    categories: &[Category],
    context: &OperatorContext,
    answers: &SemanticAnswers,
) -> ClassificationResult {
    let prepared = PreparedRules::new(rules, categories);
    let outcome = SemanticOutcome {
        available: true,
        answers: answers.clone(),
        calls: 0,
        cache_hits: 0,
        failures: Vec::new(),
    };
    classify_prepared(email_id, email, categories, &prepared, context, &outcome)
}

struct SemanticOutcome {
    available: bool,
    answers: SemanticAnswers,
    calls: usize,
    cache_hits: usize,
    failures: Vec<SemanticFailure>,
}

impl SemanticOutcome {
    fn unavailable() -> Self {
        Self {
            available: false,
            answers: SemanticAnswers::empty(),
            calls: 0,
            cache_hits: 0,
            failures: Vec::new(),
        }
    }

    fn answered(
        answers: SemanticAnswers,
        calls: usize,
        cache_hits: usize,
        failures: Vec<SemanticFailure>,
    ) -> Self {
        Self {
            available: true,
            answers,
            calls,
            cache_hits,
            failures,
        }
    }
}

/// Classifies one email against already-validated rules.
#[must_use]
fn classify_prepared(
    email_id: &str,
    email: &RuleEmail,
    categories: &[Category],
    prepared: &PreparedRules<'_>,
    context: &OperatorContext,
    outcome: &SemanticOutcome,
) -> ClassificationResult {
    let mut errors = prepared.errors.clone();
    if !outcome.available {
        for expression in prepared.unique_expressions() {
            errors.push(ClassificationError {
                code: ClassificationErrorCode::SemanticUnavailable,
                rule_id: None,
                expr: Some(expression.clone()),
                message: "规则包含语义叶子，但本次分类未提供 LLM 求值器；按 false 处理".to_owned(),
            });
        }
    }
    for failure in &outcome.failures {
        errors.push(ClassificationError {
            code: ClassificationErrorCode::SemanticFailure,
            rule_id: None,
            expr: Some(failure.expr.clone()),
            message: format!("语义叶子求值失败（{}）：{}", failure.code, failure.message),
        });
    }

    let mut matches = Vec::new();
    for (rule, tree) in &prepared.usable {
        match eval::evaluate_tree(tree, email, context, &outcome.answers) {
            Ok(evaluation) if evaluation.matched => matches.push(RuleMatch {
                rule_id: rule.id.clone(),
                rule_name: rule.name.clone(),
                category_id: rule.category_id.clone(),
            }),
            Ok(_) => {}
            Err(error) => errors.push(ClassificationError::for_rule(
                ClassificationErrorCode::EvaluationError,
                rule,
                format!("规则「{}」求值失败：{error}", rule.name),
            )),
        }
    }

    let created_at = context
        .date
        .now()
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut seen_categories = BTreeSet::new();
    let mut tags = Vec::new();
    let mut category_ids = Vec::new();
    for found in &matches {
        if !seen_categories.insert(found.category_id.clone()) {
            continue;
        }
        category_ids.push(found.category_id.clone());
        tags.push(ClassificationTag {
            email_id: email_id.to_owned(),
            category_id: found.category_id.clone(),
            rule_id: found.rule_id.clone(),
            created_at: created_at.clone(),
        });
    }

    let mut enter_todo = false;
    let mut broadcast = false;
    for tag in &tags {
        if let Some(category) = categories
            .iter()
            .find(|category| category.id == tag.category_id)
        {
            enter_todo |= category.enter_todo;
            broadcast |= category.broadcast;
        }
    }

    ClassificationResult {
        email_id: email_id.to_owned(),
        uncategorized: matches.is_empty(),
        matches,
        tags,
        category_ids,
        enter_todo,
        broadcast,
        uncategorized_id: UNCATEGORIZED_ID.to_owned(),
        uncategorized_name: UNCATEGORIZED_NAME.to_owned(),
        semantic: SemanticStats {
            requested: prepared.occurrences.len(),
            unique: prepared.unique.len(),
            calls: outcome.calls,
            cache_hits: outcome.cache_hits,
            failures: outcome.failures.clone(),
        },
        errors,
    }
}

/// The write seam recompute needs: drop every old tag for the email, then add
/// the current one. Implemented by the store; async runtimes can wrap it.
pub trait ClassificationTagStore {
    /// Store error type, propagated unchanged to the caller.
    type Error;

    /// Removes every existing tag of the email (idempotent recompute step 1).
    ///
    /// # Errors
    ///
    /// Returns the store error unchanged.
    fn remove_tags_for_email(&mut self, email_id: &str) -> Result<(), Self::Error>;

    /// Adds one tag (idempotent recompute step 2).
    ///
    /// # Errors
    ///
    /// Returns the store error unchanged.
    fn add_tag(&mut self, tag: &ClassificationTag) -> Result<(), Self::Error>;
}

/// Persists a classification result: remove old tags, then add the new ones.
///
/// # Errors
///
/// Returns the store error unchanged.
pub fn apply_classification<S: ClassificationTagStore>(
    store: &mut S,
    result: &ClassificationResult,
) -> Result<(), S::Error> {
    store.remove_tags_for_email(&result.email_id)?;
    for tag in &result.tags {
        store.add_tag(tag)?;
    }
    Ok(())
}

/// Classifies and immediately persists the tags.
///
/// # Errors
///
/// Returns the store error unchanged; classification problems are reported in
/// [`ClassificationResult::errors`] instead of failing.
pub async fn classify_and_store<S: ClassificationTagStore>(
    email_id: &str,
    email: &RuleEmail,
    rules: &[Rule],
    categories: &[Category],
    options: &ClassificationOptions<'_>,
    store: &mut S,
) -> Result<ClassificationResult, S::Error> {
    let result = classify_email(email_id, email, rules, categories, options).await;
    apply_classification(store, &result)?;
    Ok(result)
}

/// Reclassifies a batch of emails with ONE rule snapshot.
///
/// # Errors
///
/// Returns the first store error unchanged; classification problems are reported
/// per email in [`ClassificationResult::errors`].
pub async fn reclassify_emails<S: ClassificationTagStore>(
    emails: &[(String, RuleEmail)],
    rules: &[Rule],
    categories: &[Category],
    options: &ClassificationOptions<'_>,
    store: &mut S,
) -> Result<Vec<ClassificationResult>, S::Error> {
    let prepared = PreparedRules::new(rules, categories);
    let mut results = Vec::with_capacity(emails.len());
    for (email_id, email) in emails {
        let outcome = resolve_semantic(&prepared, email_id, email, options.semantic).await;
        let result = classify_prepared(
            email_id,
            email,
            categories,
            &prepared,
            options.context,
            &outcome,
        );
        apply_classification(store, &result)?;
        results.push(result);
    }
    Ok(results)
}

fn validate_stored_tree(rule: &Rule) -> Result<RuleTree, RuleTreeError> {
    let tree = RuleTree::from_wire(rule.tree.clone());
    match serde_json::to_value(&tree.root) {
        Ok(value) => parse::parse_rule_tree(&value),
        // A typed AST node always serialises; treat the impossible case as an
        // invalid tree rather than panicking.
        Err(_) => Err(RuleTreeError::new(Vec::new())),
    }
}

fn render_issues(error: &RuleTreeError) -> String {
    error
        .issues()
        .iter()
        .map(|issue| {
            let path = if issue.path.is_empty() {
                "<root>"
            } else {
                issue.path.as_str()
            };
            format!("{path}:{}", issue.code)
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use mc_llm::port::LlmPort;
    use mc_shared::domain::{LlmConfig, LlmProtocol};
    use mc_shared::rules::{
        AndNode, FieldLeaf, NotNode, RuleField, RuleOperator, RuleValue, SemanticLeaf,
    };

    use super::*;
    use crate::date::DateContext;
    use crate::fields::FieldContext;

    fn category(id: &str, enter_todo: bool, broadcast: bool) -> Category {
        Category {
            id: id.to_owned(),
            name: id.to_owned(),
            enter_todo,
            broadcast,
        }
    }

    fn rule(id: &str, name: &str, category_id: &str, order: i32, tree: RuleNode) -> Rule {
        Rule {
            id: id.to_owned(),
            name: name.to_owned(),
            category_id: category_id.to_owned(),
            tree,
            enabled: true,
            order,
        }
    }

    fn subject_contains(value: &str) -> RuleNode {
        RuleNode::Field(FieldLeaf {
            field: RuleField::Subject,
            op: RuleOperator::Contains,
            value: Some(RuleValue::String(value.to_owned())),
            which: None,
        })
    }

    fn body_contains(value: &str) -> RuleNode {
        RuleNode::Field(FieldLeaf {
            field: RuleField::Body,
            op: RuleOperator::Contains,
            value: Some(RuleValue::String(value.to_owned())),
            which: None,
        })
    }

    fn semantic(expr: &str) -> RuleNode {
        RuleNode::Semantic(SemanticLeaf {
            expr: expr.to_owned(),
        })
    }

    fn email() -> RuleEmail {
        RuleEmail {
            account_id: "acc-1".to_owned(),
            from_email: "boss@example.com".to_owned(),
            to: vec!["me@example.com".to_owned()],
            subject: "Quarterly report".to_owned(),
            body_text: "please review the deck".to_owned(),
            sent_at: "2026-05-20T09:00:00Z".to_owned(),
            ..RuleEmail::default()
        }
    }

    fn context() -> OperatorContext {
        OperatorContext::new(
            FieldContext::new(vec!["me@example.com".to_owned()]),
            DateContext::new(
                Utc.with_ymd_and_hms(2026, 5, 20, 12, 0, 0)
                    .single()
                    .expect("instant"),
                chrono_tz::Asia::Shanghai,
            ),
        )
    }

    fn classify(rules: &[Rule], categories: &[Category]) -> ClassificationResult {
        classify_with_answers(
            "mail-1",
            &email(),
            rules,
            categories,
            &context(),
            &SemanticAnswers::empty(),
        )
    }

    #[test]
    fn every_matching_rule_tags_without_short_circuit() {
        let categories = vec![category("todo", true, false), category("news", false, true)];
        let rules = vec![
            rule("r1", "subject", "todo", 0, subject_contains("quarterly")),
            rule("r2", "body", "news", 1, body_contains("review")),
        ];
        let result = classify(&rules, &categories);
        assert_eq!(result.matches.len(), 2, "both rules must be evaluated");
        assert_eq!(result.tags.len(), 2);
        assert_eq!(result.category_ids, vec!["todo", "news"]);
        assert!(result.enter_todo);
        assert!(result.broadcast);
        assert!(!result.uncategorized);
    }

    #[test]
    fn one_tag_per_category_keeps_the_first_rule_in_order() {
        let categories = vec![category("todo", true, false)];
        let rules = vec![
            rule("second", "second", "todo", 1, body_contains("review")),
            rule("first", "first", "todo", 0, subject_contains("quarterly")),
        ];
        let result = classify(&rules, &categories);
        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.tags.len(), 1);
        assert_eq!(result.tags[0].rule_id, "first");
        assert_eq!(result.category_ids, vec!["todo"]);
    }

    #[test]
    fn disabled_rules_never_match() {
        let categories = vec![category("todo", true, false)];
        let mut disabled = rule("r1", "subject", "todo", 0, subject_contains("quarterly"));
        disabled.enabled = false;
        let result = classify(&[disabled], &categories);
        assert!(result.matches.is_empty());
        assert!(result.uncategorized);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn a_missing_target_category_is_reported_and_skipped() {
        let categories = vec![category("todo", true, false)];
        let rules = vec![
            rule("r1", "orphan", "gone", 0, subject_contains("quarterly")),
            rule("r2", "live", "todo", 1, subject_contains("quarterly")),
        ];
        let result = classify(&rules, &categories);
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].rule_id, "r2");
        assert!(result.errors.iter().any(|error| {
            error.code == ClassificationErrorCode::TargetCategoryMissing
                && error.rule_id.as_deref() == Some("r1")
        }));
    }

    #[test]
    fn an_invalid_tree_is_reported_and_skipped() {
        let categories = vec![category("todo", true, false)];
        let deep = {
            let mut node = subject_contains("quarterly");
            for _ in 0..10 {
                node = RuleNode::Not(NotNode {
                    child: Box::new(node),
                });
            }
            node
        };
        let rules = vec![
            rule("deep", "deep", "todo", 0, deep),
            rule("live", "live", "todo", 1, subject_contains("quarterly")),
        ];
        let result = classify(&rules, &categories);
        assert_eq!(result.matches.len(), 1);
        assert!(result.errors.iter().any(|error| {
            error.code == ClassificationErrorCode::InvalidRuleTree
                && error.rule_id.as_deref() == Some("deep")
        }));
    }

    #[test]
    fn uncategorized_uses_the_frozen_bucket() {
        let result = classify(&[], &[]);
        assert!(result.uncategorized);
        assert_eq!(result.uncategorized_id, UNCATEGORIZED_ID);
        assert_eq!(result.uncategorized_name, UNCATEGORIZED_NAME);
        assert!(!result.enter_todo);
        assert!(!result.broadcast);
    }

    #[test]
    fn tags_carry_the_frozen_clock_instant() {
        let categories = vec![category("todo", true, false)];
        let rules = vec![rule(
            "r1",
            "subject",
            "todo",
            0,
            subject_contains("quarterly"),
        )];
        let result = classify(&rules, &categories);
        assert_eq!(result.tags[0].created_at, "2026-05-20T12:00:00.000Z");
    }

    #[test]
    fn semantic_expressions_are_collected_across_rules_and_deduped() {
        let categories = vec![category("todo", true, false)];
        let rules = vec![
            rule("r1", "same", "todo", 0, semantic("正文 在催 进度")),
            rule(
                "r2",
                "same again",
                "todo",
                1,
                RuleNode::And(AndNode {
                    children: vec![semantic("正文\n在催   进度"), body_contains("review")],
                }),
            ),
        ];
        let prepared = PreparedRules::new(&rules, &categories);
        assert_eq!(prepared.occurrences().len(), 2);
        assert_eq!(prepared.unique_expressions(), &["正文 在催 进度"]);
    }

    #[test]
    fn semantic_leaves_without_an_evaluator_are_false_and_reported() {
        let categories = vec![category("todo", true, false)];
        let rules = vec![rule("r1", "semantic", "todo", 0, semantic("正文在催进度"))];
        let prepared = PreparedRules::new(&rules, &categories);
        let outcome = SemanticOutcome {
            available: false,
            answers: SemanticAnswers::empty(),
            calls: 0,
            cache_hits: 0,
            failures: Vec::new(),
        };
        let result = classify_prepared(
            "mail-1",
            &email(),
            &categories,
            &prepared,
            &context(),
            &outcome,
        );
        assert!(result.matches.is_empty());
        assert_eq!(result.semantic.requested, 1);
        assert_eq!(result.semantic.unique, 1);
        assert_eq!(result.semantic.calls, 0);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(
            result.errors[0].code,
            ClassificationErrorCode::SemanticUnavailable
        );
        assert_eq!(result.errors[0].expr.as_deref(), Some("正文在催进度"));
    }

    #[test]
    fn precomputed_answers_drive_semantic_rules() {
        let categories = vec![category("todo", true, false)];
        let rules = vec![rule("r1", "semantic", "todo", 0, semantic("正文在催进度"))];
        let mut answers = SemanticAnswers::empty();
        answers.insert("正文在催进度", true);
        let result = classify_with_answers(
            "mail-1",
            &email(),
            &rules,
            &categories,
            &context(),
            &answers,
        );
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].rule_id, "r1");
        assert!(result.enter_todo);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn a_pure_field_rule_set_makes_zero_model_calls() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let config = LlmConfig {
                id: "llm-1".to_owned(),
                label: "fake".to_owned(),
                protocol: LlmProtocol::OpenaiCompatible,
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "fake-model".to_owned(),
                api_key_ref: None,
                temperature: 0.0,
                max_tokens: 16,
                timeout_ms: 100,
                is_default: true,
            };
            let port = LlmPort::new(config, None).expect("port");
            let evaluator = SemanticEvaluator::new(port);
            let categories = vec![category("todo", true, false)];
            let rules = vec![rule(
                "r1",
                "subject",
                "todo",
                0,
                subject_contains("quarterly"),
            )];
            let options = ClassificationOptions {
                context: &context(),
                semantic: Some(&evaluator),
            };
            let result = classify_email("mail-1", &email(), &rules, &categories, &options).await;
            assert!(result.matches.len() == 1);
            assert_eq!(result.semantic.requested, 0);
            assert_eq!(result.semantic.unique, 0);
            assert_eq!(result.semantic.calls, 0);
            assert!(result.semantic.failures.is_empty());
            assert!(result.errors.is_empty());
        });
    }

    struct MemoryTags {
        tags: Vec<ClassificationTag>,
        fail_remove: bool,
    }

    impl ClassificationTagStore for MemoryTags {
        type Error = String;

        fn remove_tags_for_email(&mut self, email_id: &str) -> Result<(), Self::Error> {
            if self.fail_remove {
                return Err("remove failed".to_owned());
            }
            self.tags.retain(|tag| tag.email_id != email_id);
            Ok(())
        }

        fn add_tag(&mut self, tag: &ClassificationTag) -> Result<(), Self::Error> {
            self.tags.push(tag.clone());
            Ok(())
        }
    }

    #[test]
    fn applying_a_result_is_idempotent() {
        let categories = vec![category("todo", true, false)];
        let rules = vec![rule(
            "r1",
            "subject",
            "todo",
            0,
            subject_contains("quarterly"),
        )];
        let result = classify(&rules, &categories);
        let mut store = MemoryTags {
            tags: Vec::new(),
            fail_remove: false,
        };
        apply_classification(&mut store, &result).expect("first apply");
        apply_classification(&mut store, &result).expect("second apply");
        assert_eq!(store.tags.len(), 1);
        assert_eq!(store.tags[0].category_id, "todo");
    }

    #[test]
    fn disabling_the_rule_removes_the_stale_tag_on_recompute() {
        let categories = vec![category("todo", true, false)];
        let matching = vec![rule(
            "r1",
            "subject",
            "todo",
            0,
            subject_contains("quarterly"),
        )];
        let mut store = MemoryTags {
            tags: Vec::new(),
            fail_remove: false,
        };
        let first = classify(&matching, &categories);
        apply_classification(&mut store, &first).expect("apply");
        assert_eq!(store.tags.len(), 1);

        let disabled = vec![];
        let second = classify(&disabled, &categories);
        apply_classification(&mut store, &second).expect("recompute");
        assert!(store.tags.is_empty(), "the stale tag must disappear");
        assert!(second.uncategorized);
    }

    #[test]
    fn store_errors_propagate_unchanged() {
        let mut store = MemoryTags {
            tags: Vec::new(),
            fail_remove: true,
        };
        let result = classify(&[], &[]);
        assert_eq!(
            apply_classification(&mut store, &result),
            Err("remove failed".to_owned())
        );
    }

    #[test]
    fn every_error_code_has_a_wire_name() {
        let codes = [
            ClassificationErrorCode::TargetCategoryMissing,
            ClassificationErrorCode::InvalidRuleTree,
            ClassificationErrorCode::EvaluationError,
            ClassificationErrorCode::SemanticUnavailable,
            ClassificationErrorCode::SemanticFailure,
        ];
        let names: BTreeSet<&str> = codes.iter().map(|code| code.as_str()).collect();
        assert_eq!(names.len(), codes.len());
        assert!(names.contains("semantic_failure"));
    }
}
