//! Rule condition-tree evaluation for a single message.
//!
//! The engine walks the whole tree: **every leaf is visited exactly once and no
//! `AND`/`OR` short-circuits**. That is deliberate (AC-M1-12 "多标签不短路" and
//! AC-M1-13 "每叶子只求值一次"): the classification pass must be able to report
//! how much work a rule caused, and a semantic leaf must never be skipped just
//! because an earlier sibling decided the group. `AND`/`OR` still combine the
//! already-computed child values with their usual boolean meaning.
//!
//! Semantic leaves never call a model here. [`SemanticAnswers`] is the resolved
//! expression → verdict map produced once per email (and shared across every
//! rule by [`crate::classify`]); an unanswered expression is `false`, so a
//! semantic rule degrades to "no match" instead of aborting synchronisation.
//!
//! A tree deeper than [`RULE_MAX_DEPTH`] is rejected with a typed error even
//! though [`crate::parse`] already rejects it at the boundary: evaluation never
//! assumes its caller validated the tree.
//!
//! Field verdicts come from [`crate::operators::evaluate`], which implements the
//! frozen v1.1 leaf semantics (normalisation, multi-candidate ANY/ALL, missing
//! fields are `false`, dates in the profile timezone).

use std::collections::BTreeMap;

use mc_shared::rules::{
    AndNode, FieldLeaf, NotNode, OrNode, RULE_MAX_DEPTH, RuleNode, RuleTree, SemanticLeaf,
};

use crate::ast::normalize_semantic_expression;
use crate::fields::RuleEmail;
use crate::operators::{self, OperatorContext, OperatorError};

/// Why a condition tree could not be evaluated.
///
/// Every variant is a *rule* defect, never a message defect: a missing or
/// malformed message field is `false`, not an error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleEvaluationError {
    /// The tree nests deeper than [`RULE_MAX_DEPTH`] logical levels.
    #[error("rule tree depth {depth} exceeds the maximum of {RULE_MAX_DEPTH}")]
    DepthExceeded {
        /// Depth the rejected tree reported.
        depth: u8,
    },
    /// A field leaf is not valid for its field (validated trees never hit it).
    #[error(transparent)]
    Operator(#[from] OperatorError),
}

/// How many leaves one evaluation visited.
///
/// Semantic leaves are counted per *occurrence* in the tree, not per unique
/// expression; the model-call deduplication happens one level up, in
/// [`crate::classify`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EvaluationStats {
    /// Field leaves evaluated.
    pub field_leaves: usize,
    /// Semantic leaves resolved.
    pub semantic_leaves: usize,
}

/// Verdict plus the leaf counts that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeEvaluation {
    /// Whether the message satisfies the tree.
    pub matched: bool,
    /// Leaves visited while deciding.
    pub stats: EvaluationStats,
}

/// Resolved semantic-leaf verdicts for one email, keyed by normalised
/// expression.
///
/// Keys are normalised with [`normalize_semantic_expression`], so lookups are
/// whitespace-insensitive; an absent key is `false`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SemanticAnswers {
    values: BTreeMap<String, bool>,
}

impl SemanticAnswers {
    /// Wraps a map that is already keyed by normalised expressions.
    #[must_use]
    pub fn new(values: BTreeMap<String, bool>) -> Self {
        Self { values }
    }

    /// No answers at all: every semantic leaf is `false`.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Records a verdict; the expression is normalised before insertion.
    pub fn insert(&mut self, expression: &str, value: bool) {
        let expression = normalize_semantic_expression(expression);
        if !expression.is_empty() {
            self.values.insert(expression, value);
        }
    }

    /// The verdict for an expression, `false` when it was never resolved.
    #[must_use]
    pub fn get(&self, expression: &str) -> bool {
        let expression = normalize_semantic_expression(expression);
        self.values.get(&expression).copied().unwrap_or(false)
    }

    /// Number of resolved expressions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether no expression was resolved.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// The underlying map (normalised expressions → verdicts).
    #[must_use]
    pub fn values(&self) -> &BTreeMap<String, bool> {
        &self.values
    }
}

/// Resolves one semantic expression to a verdict.
///
/// Production uses [`SemanticAnswers`]; tests use counting resolvers to prove
/// that every leaf is visited exactly once.
pub trait SemanticResolver {
    /// The verdict for a normalised expression; unanswered is `false`.
    fn resolve(&self, expression: &str) -> bool;
}

impl SemanticResolver for SemanticAnswers {
    fn resolve(&self, expression: &str) -> bool {
        self.get(expression)
    }
}

impl SemanticResolver for BTreeMap<String, bool> {
    fn resolve(&self, expression: &str) -> bool {
        self.get(&normalize_semantic_expression(expression))
            .copied()
            .unwrap_or(false)
    }
}

/// Evaluates a whole tree for one message.
///
/// Visits every leaf (no short-circuit) and reports the counts.
///
/// # Errors
///
/// Returns [`RuleEvaluationError::DepthExceeded`] for a tree deeper than
/// [`RULE_MAX_DEPTH`], and [`RuleEvaluationError::Operator`] when a leaf is
/// invalid for its field.
pub fn evaluate_tree(
    tree: &RuleTree,
    email: &RuleEmail,
    context: &OperatorContext,
    semantic: &dyn SemanticResolver,
) -> Result<TreeEvaluation, RuleEvaluationError> {
    let depth = tree.depth();
    if depth > RULE_MAX_DEPTH {
        return Err(RuleEvaluationError::DepthExceeded { depth });
    }
    let mut stats = EvaluationStats::default();
    let matched = evaluate_node(&tree.root, email, context, semantic, &mut stats)?;
    Ok(TreeEvaluation { matched, stats })
}

/// Convenience wrapper returning only the verdict.
///
/// # Errors
///
/// Same as [`evaluate_tree`].
pub fn matches(
    tree: &RuleTree,
    email: &RuleEmail,
    context: &OperatorContext,
    semantic: &dyn SemanticResolver,
) -> Result<bool, RuleEvaluationError> {
    evaluate_tree(tree, email, context, semantic).map(|evaluation| evaluation.matched)
}

fn evaluate_node(
    node: &RuleNode,
    email: &RuleEmail,
    context: &OperatorContext,
    semantic: &dyn SemanticResolver,
    stats: &mut EvaluationStats,
) -> Result<bool, RuleEvaluationError> {
    match node {
        RuleNode::Field(leaf) => {
            stats.field_leaves = stats.field_leaves.saturating_add(1);
            Ok(operators::evaluate(leaf, email, context)?)
        }
        RuleNode::Semantic(leaf) => {
            stats.semantic_leaves = stats.semantic_leaves.saturating_add(1);
            Ok(resolve_semantic(leaf, semantic))
        }
        RuleNode::Not(node) => Ok(!evaluate_node(
            &node.child,
            email,
            context,
            semantic,
            stats,
        )?),
        RuleNode::And(node) => evaluate_and(node, email, context, semantic, stats),
        RuleNode::Or(node) => evaluate_or(node, email, context, semantic, stats),
    }
}

// Every child is evaluated BEFORE combining; `acc &= value` can therefore not
// skip a sibling (the value is already computed). Do not rewrite this into a
// `break`/`return false` early exit: the whole point is that no leaf is skipped.
fn evaluate_and(
    node: &AndNode,
    email: &RuleEmail,
    context: &OperatorContext,
    semantic: &dyn SemanticResolver,
    stats: &mut EvaluationStats,
) -> Result<bool, RuleEvaluationError> {
    let mut matched = true;
    for child in &node.children {
        let value = evaluate_node(child, email, context, semantic, stats)?;
        matched &= value;
    }
    Ok(matched)
}

fn evaluate_or(
    node: &OrNode,
    email: &RuleEmail,
    context: &OperatorContext,
    semantic: &dyn SemanticResolver,
    stats: &mut EvaluationStats,
) -> Result<bool, RuleEvaluationError> {
    let mut matched = false;
    for child in &node.children {
        let value = evaluate_node(child, email, context, semantic, stats)?;
        matched |= value;
    }
    Ok(matched)
}

fn resolve_semantic(leaf: &SemanticLeaf, semantic: &dyn SemanticResolver) -> bool {
    let expression = normalize_semantic_expression(&leaf.expr);
    if expression.is_empty() {
        return false;
    }
    semantic.resolve(&expression)
}

/// Builds a field leaf (test and seed helper).
#[must_use]
pub fn field_leaf(
    field: mc_shared::rules::RuleField,
    op: mc_shared::rules::RuleOperator,
) -> FieldLeaf {
    FieldLeaf {
        field,
        op,
        value: None,
        which: None,
    }
}

/// Builds a field leaf with a literal value.
#[must_use]
pub fn field_leaf_with(
    field: mc_shared::rules::RuleField,
    op: mc_shared::rules::RuleOperator,
    value: mc_shared::rules::RuleValue,
) -> FieldLeaf {
    FieldLeaf {
        field,
        op,
        value: Some(value),
        which: None,
    }
}

/// Wraps a node in `NOT` (test and seed helper).
#[must_use]
pub fn not(child: RuleNode) -> RuleNode {
    RuleNode::Not(NotNode {
        child: Box::new(child),
    })
}

/// Builds an `AND` group.
#[must_use]
pub fn and(children: Vec<RuleNode>) -> RuleNode {
    RuleNode::And(AndNode { children })
}

/// Builds an `OR` group.
#[must_use]
pub fn or(children: Vec<RuleNode>) -> RuleNode {
    RuleNode::Or(OrNode { children })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use chrono::{TimeZone, Utc};
    use mc_shared::rules::{RuleField, RuleNode, RuleOperator, RuleValue};

    use super::*;
    use crate::date::DateContext;
    use crate::fields::FieldContext;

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

    fn text(field: RuleField, op: RuleOperator, value: &str) -> RuleNode {
        RuleNode::Field(field_leaf_with(
            field,
            op,
            RuleValue::String(value.to_owned()),
        ))
    }

    fn tree(node: RuleNode) -> RuleTree {
        RuleTree::new(node)
    }

    fn evaluate(node: RuleNode) -> TreeEvaluation {
        evaluate_tree(&tree(node), &email(), &context(), &SemanticAnswers::empty())
            .expect("evaluation")
    }

    #[test]
    fn and_or_not_follow_boolean_semantics() {
        let both = and(vec![
            text(RuleField::Subject, RuleOperator::Contains, "quarterly"),
            text(RuleField::Body, RuleOperator::Contains, "review"),
        ]);
        assert!(evaluate(both).matched);

        let either = or(vec![
            text(RuleField::Subject, RuleOperator::Contains, "nope"),
            text(RuleField::Body, RuleOperator::Contains, "review"),
        ]);
        assert!(evaluate(either).matched);

        let negated = not(text(RuleField::Subject, RuleOperator::Contains, "nope"));
        assert!(evaluate(negated).matched);
    }

    #[test]
    fn and_does_not_short_circuit() {
        let node = and(vec![
            text(RuleField::Subject, RuleOperator::Contains, "absent"),
            text(RuleField::Body, RuleOperator::Contains, "review"),
        ]);
        let evaluation = evaluate(node);
        assert!(!evaluation.matched);
        assert_eq!(
            evaluation.stats.field_leaves, 2,
            "the second leaf must still be evaluated"
        );
    }

    #[test]
    fn or_does_not_short_circuit() {
        let node = or(vec![
            text(RuleField::Subject, RuleOperator::Contains, "quarterly"),
            text(RuleField::Body, RuleOperator::Contains, "review"),
        ]);
        let evaluation = evaluate(node);
        assert!(evaluation.matched);
        assert_eq!(evaluation.stats.field_leaves, 2);
    }

    #[test]
    fn each_leaf_is_visited_exactly_once() {
        let node = and(vec![
            text(RuleField::Subject, RuleOperator::Contains, "quarterly"),
            or(vec![
                text(RuleField::Body, RuleOperator::Contains, "review"),
                not(RuleNode::Field(field_leaf(
                    RuleField::Subject,
                    RuleOperator::Exists,
                ))),
            ]),
        ]);
        let evaluation = evaluate(node);
        assert_eq!(evaluation.stats.field_leaves, 3);
    }

    struct CountingResolver {
        calls: Cell<usize>,
        answer: bool,
    }

    impl SemanticResolver for CountingResolver {
        fn resolve(&self, _expression: &str) -> bool {
            self.calls.set(self.calls.get() + 1);
            self.answer
        }
    }

    #[test]
    fn semantic_leaves_are_resolved_through_the_answers() {
        let node = or(vec![
            RuleNode::Semantic(SemanticLeaf {
                expr: "正文在催进度".to_owned(),
            }),
            text(RuleField::Subject, RuleOperator::Contains, "quarterly"),
        ]);
        let mut answers = SemanticAnswers::empty();
        answers.insert("正文在催进度", true);
        let evaluation =
            evaluate_tree(&tree(node.clone()), &email(), &context(), &answers).expect("evaluation");
        assert!(evaluation.matched);
        assert_eq!(evaluation.stats.semantic_leaves, 1);

        let bare = RuleNode::Semantic(SemanticLeaf {
            expr: "正文在催进度".to_owned(),
        });
        let evaluation = evaluate(bare);
        assert!(!evaluation.matched, "an unanswered expression is false");
        assert_eq!(evaluation.stats.semantic_leaves, 1);
    }

    #[test]
    fn semantic_leaf_is_resolved_once_per_node() {
        let resolver = CountingResolver {
            calls: Cell::new(0),
            answer: true,
        };
        let node = or(vec![
            RuleNode::Semantic(SemanticLeaf {
                expr: "正文在催进度".to_owned(),
            }),
            text(RuleField::Subject, RuleOperator::Contains, "quarterly"),
        ]);
        let evaluation =
            evaluate_tree(&tree(node), &email(), &context(), &resolver).expect("evaluation");
        assert!(evaluation.matched);
        assert_eq!(resolver.calls.get(), 1);
    }

    #[test]
    fn semantic_answers_are_whitespace_insensitive() {
        let mut answers = SemanticAnswers::empty();
        answers.insert("  正文\n在催   进度 ", true);
        assert!(answers.get("正文 在催 进度"));
        assert_eq!(answers.len(), 1);
        assert!(!answers.is_empty());
    }

    #[test]
    fn depth_beyond_the_limit_is_rejected() {
        let mut node = text(RuleField::Subject, RuleOperator::Contains, "x");
        for _ in 0..8 {
            node = not(node);
        }
        assert!(
            evaluate_tree(
                &tree(node.clone()),
                &email(),
                &context(),
                &SemanticAnswers::empty()
            )
            .is_ok(),
            "depth 8 is allowed"
        );

        let too_deep = not(node);
        let error = evaluate_tree(
            &tree(too_deep),
            &email(),
            &context(),
            &SemanticAnswers::empty(),
        )
        .expect_err("depth 9");
        assert!(matches!(
            error,
            RuleEvaluationError::DepthExceeded { depth: 9 }
        ));
    }

    #[test]
    fn invalid_leaf_reports_a_typed_operator_error() {
        let node = RuleNode::Field(FieldLeaf {
            field: RuleField::Subject,
            op: RuleOperator::Gt,
            value: Some(RuleValue::Number(serde_json::Number::from(3))),
            which: None,
        });
        let error = evaluate_tree(&tree(node), &email(), &context(), &SemanticAnswers::empty())
            .expect_err("unsupported operator");
        assert!(matches!(
            error,
            RuleEvaluationError::Operator(OperatorError::UnsupportedOperator { .. })
        ));
    }

    #[test]
    fn missing_field_is_false_and_not_missing_is_true() {
        let exists = RuleNode::Field(field_leaf(RuleField::ListId, RuleOperator::Exists));
        assert!(!evaluate(exists.clone()).matched);
        assert!(evaluate(not(exists)).matched);
    }
}
