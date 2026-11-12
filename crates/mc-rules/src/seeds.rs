//! The two built-in starter rules (「点名给我」 and 「群发/通知」) and their
//! once-only / editable / deletable lifecycle.
//!
//! Port of `packages/shared/src/rules.ts` (`SEED_BROADCAST_RULE`,
//! `buildSeedPersonalRule`, `planSeedPersonalReconcile`) and of the store-side
//! contract in `docs/upgrade-v1.1.md` §4:
//!
//! * 「群发/通知」 is a pure FIELD tree — zero model calls, independent of the
//!   profile. It replicates the v1 R4 strong signals: `List-Id`,
//!   `Precedence: bulk|list|junk`, `Auto-Submitted` (present and not `no`),
//!   a no-reply sender, and `To+Cc >= 10` distinct recipients.
//! * 「点名给我」 only exists when the profile has matchable identity terms
//!   (name/alias >= 2 compact characters, full email, or an email local part
//!   >= 3 characters). An empty profile NEVER produces an inert personal rule.
//! * The two rules are ordinary `Category`/`Rule` rows with STABLE ids, so the
//!   user can edit or delete them like any other rule.
//! * Only-once is the caller's marker: [`plan_initial_seed`] returns nothing
//!   once `meta.rules_seeded` exists, so a deleted seed is never replayed.
//!   [`plan_personal_reconcile`] re-expands 「点名给我」 on profile saves and
//!   refuses to touch a row the user edited or deleted (tombstone).
//!
//! The engine is pure: it never writes. The store applies the plans and owns the
//! meta markers ([`META_RULES_SEEDED`], [`META_SEED_PERSONAL_DELETED`],
//! [`META_SEED_PERSONAL_HASH`]). [`seed_tree_json`] renders the canonical
//! storage JSON so the store can hash it with its own `sha2` dependency; this
//! crate deliberately grows no hashing dependency for one marker.

use std::collections::BTreeSet;

use mc_shared::domain::{Category, Rule};
use mc_shared::rules::{
    AndNode, FieldLeaf, NotNode, OrNode, RuleField, RuleNode, RuleOperator, RuleTree, RuleValue,
};

use crate::ast::RuleTreeError;
use crate::ast::collect_semantic_expressions;
use crate::parse;

/// Stable id of the 「点名给我」 category.
pub const SEED_CATEGORY_PERSONAL_ID: &str = "seed-category-personal";
/// Stable id of the 「群发/通知」 category.
pub const SEED_CATEGORY_BROADCAST_ID: &str = "seed-category-broadcast";
/// Stable id of the 「点名给我」 rule.
pub const SEED_RULE_PERSONAL_ID: &str = "seed-rule-personal";
/// Stable id of the 「群发/通知」 rule.
pub const SEED_RULE_BROADCAST_ID: &str = "seed-rule-broadcast";
/// Display name of the 「点名给我」 category.
pub const SEED_CATEGORY_PERSONAL_NAME: &str = "点名给我";
/// Display name of the 「群发/通知」 category.
pub const SEED_CATEGORY_BROADCAST_NAME: &str = "群发/通知";

/// `meta` marker meaning the first seed pass already ran (never replay).
pub const META_RULES_SEEDED: &str = "rules_seeded";
/// `meta` marker with the first seed pass timestamp (diagnostics only).
pub const META_RULES_SEEDED_AT: &str = "rules_seeded_at";
/// `meta` tombstone: the user deleted 「点名给我」; never recreate it.
pub const META_SEED_PERSONAL_DELETED: &str = "seed_personal_deleted";
/// `meta` marker with the seed-written tree hash (edit detection).
pub const META_SEED_PERSONAL_HASH: &str = "seed_personal_hash";

/// Identity words a profile contributes to 「点名给我」.
///
/// `names` holds display names and aliases; `emails` holds every address the
/// user owns. Both the full address (`contains`) and a local part of at least
/// three characters (`wholeWord`) participate, replicating v1 R3.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeedIdentity {
    /// Display names / aliases.
    pub names: Vec<String>,
    /// Owned email addresses.
    pub emails: Vec<String>,
}

/// A seed rule cannot be built from the given identity / tree.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SeedError {
    /// 「点名给我」 was requested without a single matchable identity term.
    #[error("「点名给我」需要至少一个姓名/别名/邮箱")]
    NoIdentity,
    /// A built-in tree failed the frozen AST boundary (a programming error).
    #[error(transparent)]
    InvalidTree(#[from] RuleTreeError),
}

/// Category part of a seed rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedCategory {
    /// Stable id.
    pub id: String,
    /// Unique name.
    pub name: String,
    /// Routes matching mail into extraction.
    pub enter_todo: bool,
    /// Routes matching mail to the broadcast reminder card only.
    pub broadcast: bool,
}

/// A seed rule: category + condition tree + flags, with stable ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedRule {
    /// Stable rule id.
    pub id: String,
    /// Unique rule name.
    pub name: String,
    /// Target category.
    pub category: SeedCategory,
    /// Validated condition tree.
    pub tree: RuleTree,
    /// Whether it participates in classification.
    pub enabled: bool,
    /// Display / evaluation order (personal 0, broadcast 1).
    pub order: i32,
}

/// Domain entities a first seed pass inserts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeedEntities {
    /// Categories to insert (one per rule).
    pub categories: Vec<Category>,
    /// Rules to insert.
    pub rules: Vec<Rule>,
}

/// Why 「点名给我」 is not being (re)written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SeedSkipReason {
    /// The profile has no matchable identity words.
    NoIdentity,
    /// The user deleted the rule (tombstone); never recreate it.
    Deleted,
    /// The user edited the rule; keep the user's version.
    Edited,
    /// The persisted tree already equals the target tree.
    Unchanged,
}

/// What [`plan_personal_reconcile`] decided to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedPersonalPlan {
    /// Nothing to write.
    Skip(SeedSkipReason),
    /// The row is missing; create it.
    Create(SeedRule),
    /// Identity words changed; overwrite the untouched seed tree.
    Update(SeedRule),
}

/// Persisted state the store passes in for the 「点名给我」 decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedPersonalState {
    /// Currently persisted tree, `None` when the row does not exist.
    pub tree: Option<RuleTree>,
    /// The user edited the tree (its hash differs from the seed-written hash).
    pub edited: bool,
    /// The user deleted the rule (tombstone).
    pub deleted: bool,
}

/// Whether the identity has at least one matchable term.
#[must_use]
pub fn has_seed_identity(identity: Option<&SeedIdentity>) -> bool {
    identity.is_some_and(|identity| !identity_terms(identity).is_empty())
}

/// Whether a rule id is the 「点名给我」 seed (its deletion writes the tombstone).
#[must_use]
pub fn is_personal_seed_rule(id: &str) -> bool {
    id == SEED_RULE_PERSONAL_ID
}

/// The 「群发/通知」 seed rule (pure field tree, zero model calls).
#[must_use]
pub fn seed_broadcast_rule() -> SeedRule {
    SeedRule {
        id: SEED_RULE_BROADCAST_ID.to_owned(),
        name: SEED_CATEGORY_BROADCAST_NAME.to_owned(),
        category: SeedCategory {
            id: SEED_CATEGORY_BROADCAST_ID.to_owned(),
            name: SEED_CATEGORY_BROADCAST_NAME.to_owned(),
            enter_todo: false,
            broadcast: true,
        },
        tree: broadcast_tree(),
        enabled: true,
        order: 1,
    }
}

/// Builds the 「点名给我」 seed rule from a profile identity.
///
/// # Errors
///
/// Returns [`SeedError::NoIdentity`] when the identity has no matchable term.
pub fn build_seed_personal_rule(identity: &SeedIdentity) -> Result<SeedRule, SeedError> {
    let terms = identity_terms(identity);
    if terms.is_empty() {
        return Err(SeedError::NoIdentity);
    }
    let leaves: Vec<RuleNode> = terms
        .iter()
        .map(|term| {
            RuleNode::Field(FieldLeaf {
                field: RuleField::Body,
                op: term.op.operator(),
                value: Some(RuleValue::String(term.value.clone())),
                which: None,
            })
        })
        .collect();
    let root = if leaves.len() == 1 {
        leaves.into_iter().next().ok_or(SeedError::NoIdentity)?
    } else {
        RuleNode::Or(OrNode { children: leaves })
    };
    Ok(SeedRule {
        id: SEED_RULE_PERSONAL_ID.to_owned(),
        name: SEED_CATEGORY_PERSONAL_NAME.to_owned(),
        category: SeedCategory {
            id: SEED_CATEGORY_PERSONAL_ID.to_owned(),
            name: SEED_CATEGORY_PERSONAL_NAME.to_owned(),
            enter_todo: true,
            broadcast: false,
        },
        tree: RuleTree::new(root),
        enabled: true,
        order: 0,
    })
}

/// Builds the seed entities for a first pass: 「点名给我」 (only with identity)
/// then 「群发/通知」.
///
/// Repeating the call with the same identity returns equal entities (stable
/// ids); "exactly once" is enforced by [`plan_initial_seed`]'s marker.
///
/// # Errors
///
/// Returns [`SeedError`] when a built-in tree fails validation.
pub fn build_seed_entities(identity: Option<&SeedIdentity>) -> Result<SeedEntities, SeedError> {
    let mut seeds = Vec::new();
    if let Some(identity) = identity
        && has_seed_identity(Some(identity))
    {
        seeds.push(build_seed_personal_rule(identity)?);
    }
    seeds.push(seed_broadcast_rule());
    entities_from_seeds(&seeds)
}

/// First-pass plan respecting the once-only marker.
///
/// `rules_seeded` is `meta.rules_seeded` presence: once true the store must
/// never insert seeds again, so a rule the user deleted is never replayed.
///
/// # Errors
///
/// Returns [`SeedError`] when a built-in tree fails validation.
pub fn plan_initial_seed(
    identity: Option<&SeedIdentity>,
    rules_seeded: bool,
) -> Result<SeedEntities, SeedError> {
    if rules_seeded {
        return Ok(SeedEntities::default());
    }
    build_seed_entities(identity)
}

/// Decides whether to create/update 「点名给我」 on a profile save.
///
/// Precedence (frozen by `docs/upgrade-v1.1.md` §4): no identity → nothing;
/// tombstone → never; user-edited → keep the user's version; missing → create;
/// identical → nothing; changed identity → update.
///
/// # Errors
///
/// Returns [`SeedError`] only if the rebuilt tree fails validation.
pub fn plan_personal_reconcile(
    identity: Option<&SeedIdentity>,
    state: &SeedPersonalState,
) -> Result<SeedPersonalPlan, SeedError> {
    if !has_seed_identity(identity) {
        return Ok(SeedPersonalPlan::Skip(SeedSkipReason::NoIdentity));
    }
    if state.deleted {
        return Ok(SeedPersonalPlan::Skip(SeedSkipReason::Deleted));
    }
    if state.edited {
        return Ok(SeedPersonalPlan::Skip(SeedSkipReason::Edited));
    }
    let identity = identity.ok_or(SeedError::NoIdentity)?;
    let rule = build_seed_personal_rule(identity)?;
    match &state.tree {
        None => Ok(SeedPersonalPlan::Create(rule)),
        Some(existing) if *existing == rule.tree => {
            Ok(SeedPersonalPlan::Skip(SeedSkipReason::Unchanged))
        }
        Some(_) => Ok(SeedPersonalPlan::Update(rule)),
    }
}

/// Semantic expressions inside the seed trees.
///
/// Both seeds are pure field trees, so this is always empty — the assertion the
/// classifier's "0 model calls" guarantee rests on. The helper exists so callers
/// and tests can prove it instead of trusting the comment.
///
/// # Errors
///
/// Returns [`SeedError`] when a built-in tree fails validation.
pub fn seed_semantic_expressions(
    identity: Option<&SeedIdentity>,
) -> Result<Vec<String>, SeedError> {
    let entities = build_seed_entities(identity)?;
    let mut expressions = Vec::new();
    for rule in &entities.rules {
        let tree = RuleTree::from_wire(rule.tree.clone());
        expressions.extend(collect_semantic_expressions(&tree));
    }
    Ok(expressions)
}

/// Canonical storage JSON of a tree (`{"version":1,"root":…}`).
///
/// The store hashes THIS text (sha256) for `meta.seed_personal_hash`; keeping
/// the canonical text in the engine means edit detection never depends on object
/// key order or on a second serialiser.
///
/// # Errors
///
/// Returns [`RuleTreeError`] when the tree does not pass the AST boundary.
pub fn seed_tree_json(tree: &RuleTree) -> Result<String, RuleTreeError> {
    parse::serialize_rule_tree(tree)
}

fn entities_from_seeds(seeds: &[SeedRule]) -> Result<SeedEntities, SeedError> {
    let mut categories = Vec::with_capacity(seeds.len());
    let mut rules = Vec::with_capacity(seeds.len());
    for seed in seeds {
        validate_tree(&seed.tree)?;
        categories.push(Category {
            id: seed.category.id.clone(),
            name: seed.category.name.clone(),
            enter_todo: seed.category.enter_todo,
            broadcast: seed.category.broadcast,
        });
        rules.push(Rule {
            id: seed.id.clone(),
            name: seed.name.clone(),
            category_id: seed.category.id.clone(),
            tree: seed.tree.to_wire(),
            enabled: seed.enabled,
            order: seed.order,
        });
    }
    Ok(SeedEntities { categories, rules })
}

fn validate_tree(tree: &RuleTree) -> Result<(), RuleTreeError> {
    let value = serde_json::to_value(&tree.root).map_err(|_| RuleTreeError::new(Vec::new()))?;
    parse::parse_rule_tree(&value)?;
    Ok(())
}

fn broadcast_tree() -> RuleTree {
    RuleTree::new(RuleNode::Or(OrNode {
        children: vec![
            RuleNode::Field(FieldLeaf {
                field: RuleField::ListId,
                op: RuleOperator::Exists,
                value: None,
                which: None,
            }),
            RuleNode::Field(FieldLeaf {
                field: RuleField::Precedence,
                op: RuleOperator::In,
                value: Some(RuleValue::StringList(vec![
                    "bulk".to_owned(),
                    "list".to_owned(),
                    "junk".to_owned(),
                ])),
                which: None,
            }),
            RuleNode::And(AndNode {
                children: vec![
                    RuleNode::Field(FieldLeaf {
                        field: RuleField::AutoSubmitted,
                        op: RuleOperator::Exists,
                        value: None,
                        which: None,
                    }),
                    RuleNode::Not(NotNode {
                        child: Box::new(RuleNode::Field(FieldLeaf {
                            field: RuleField::AutoSubmitted,
                            op: RuleOperator::Equals,
                            value: Some(RuleValue::String("no".to_owned())),
                            which: None,
                        })),
                    }),
                ],
            }),
            RuleNode::Field(FieldLeaf {
                field: RuleField::FromIsNoReply,
                op: RuleOperator::IsTrue,
                value: None,
                which: None,
            }),
            RuleNode::Field(FieldLeaf {
                field: RuleField::RecipientCount,
                op: RuleOperator::Gte,
                value: Some(RuleValue::Number(serde_json::Number::from(10))),
                which: None,
            }),
        ],
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityOp {
    WholeWord,
    Contains,
}

impl IdentityOp {
    fn operator(self) -> RuleOperator {
        match self {
            Self::WholeWord => RuleOperator::WholeWord,
            Self::Contains => RuleOperator::Contains,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::WholeWord => "wholeWord",
            Self::Contains => "contains",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IdentityTerm {
    value: String,
    op: IdentityOp,
}

/// v1's `compactText`: NFKC + remove all whitespace + lowercase.
fn compact_identity_text(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

/// Identity terms in the frozen v1 R3 order: names → emails → email local parts.
fn identity_terms(identity: &SeedIdentity) -> Vec<IdentityTerm> {
    let mut seen = BTreeSet::new();
    let mut terms = Vec::new();
    let mut push = |raw: &str, op: IdentityOp| {
        let value = raw.trim();
        if value.is_empty() {
            return;
        }
        let key = format!("{}:{}", op.key(), value.to_lowercase());
        if seen.insert(key) {
            terms.push(IdentityTerm {
                value: value.to_owned(),
                op,
            });
        }
    };

    for name in &identity.names {
        if compact_identity_text(name).chars().count() < 2 {
            continue;
        }
        push(name, IdentityOp::WholeWord);
    }
    for email in &identity.emails {
        push(email, IdentityOp::Contains);
        let local_part = email.split('@').next().unwrap_or("").trim();
        if local_part.chars().count() >= 3 {
            push(local_part, IdentityOp::WholeWord);
        }
    }
    terms
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::date::DateContext;
    use crate::eval::{SemanticAnswers, evaluate_tree};
    use crate::fields::{FieldContext, RuleEmail};
    use crate::operators::OperatorContext;

    fn identity() -> SeedIdentity {
        SeedIdentity {
            names: vec!["张三".to_owned()],
            emails: vec!["zhangsan@example.com".to_owned()],
        }
    }

    fn email() -> RuleEmail {
        RuleEmail {
            account_id: "acc-1".to_owned(),
            from_email: "boss@example.com".to_owned(),
            to: vec!["me@example.com".to_owned()],
            subject: "hello".to_owned(),
            body_text: "hello 张三, please read".to_owned(),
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

    fn evaluate(tree: &RuleTree, email: &RuleEmail) -> bool {
        evaluate_tree(tree, email, &context(), &SemanticAnswers::empty())
            .expect("evaluation")
            .matched
    }

    #[test]
    fn the_broadcast_seed_has_the_frozen_shape() {
        let seed = seed_broadcast_rule();
        assert_eq!(seed.id, "seed-rule-broadcast");
        assert_eq!(seed.name, "群发/通知");
        assert_eq!(seed.category.id, "seed-category-broadcast");
        assert_eq!(seed.category.name, "群发/通知");
        assert!(!seed.category.enter_todo);
        assert!(seed.category.broadcast);
        assert!(seed.enabled);
        assert_eq!(seed.order, 1);
        assert!(matches!(seed.tree.root, RuleNode::Or(_)));
        assert_eq!(seed.tree.depth(), 3, "or → and → not → leaf");
        validate_tree(&seed.tree).expect("valid tree");
    }

    #[test]
    fn the_broadcast_seed_fires_on_every_r4_signal() {
        let tree = seed_broadcast_rule().tree;

        let mut list_mail = email();
        list_mail
            .headers
            .insert("List-Id".to_owned(), "<list.example.com>".to_owned());
        assert!(evaluate(&tree, &list_mail));

        let mut bulk = email();
        bulk.headers
            .insert("Precedence".to_owned(), "bulk".to_owned());
        assert!(evaluate(&tree, &bulk));

        let mut auto = email();
        auto.headers
            .insert("Auto-Submitted".to_owned(), "auto-generated".to_owned());
        assert!(evaluate(&tree, &auto));
        let mut auto_no = email();
        auto_no
            .headers
            .insert("Auto-Submitted".to_owned(), "no".to_owned());
        assert!(
            !evaluate(&tree, &auto_no),
            "Auto-Submitted: no is not a signal"
        );

        let mut no_reply = email();
        no_reply.from_email = "no-reply@example.com".to_owned();
        assert!(evaluate(&tree, &no_reply));

        let mut many = email();
        many.to = (0..5)
            .map(|index| format!("to{index}@example.com"))
            .collect();
        many.cc = (0..5)
            .map(|index| format!("cc{index}@example.com"))
            .collect();
        assert!(evaluate(&tree, &many));

        assert!(!evaluate(&tree, &email()), "ordinary mail is not broadcast");
    }

    #[test]
    fn the_personal_seed_expands_names_emails_and_local_parts() {
        let rule = build_seed_personal_rule(&identity()).expect("personal seed");
        assert_eq!(rule.id, "seed-rule-personal");
        assert_eq!(rule.name, "点名给我");
        assert!(rule.category.enter_todo);
        assert!(!rule.category.broadcast);
        assert_eq!(rule.order, 0);
        validate_tree(&rule.tree).expect("valid tree");

        assert!(evaluate(&rule.tree, &email()));
        let mut by_email = email();
        by_email.body_text = "write to zhangsan@example.com".to_owned();
        assert!(evaluate(&rule.tree, &by_email));
        let mut by_local = email();
        by_local.body_text = "zhangsan asked".to_owned();
        assert!(evaluate(&rule.tree, &by_local));
        let mut other = email();
        other.body_text = "hello 李四".to_owned();
        assert!(!evaluate(&rule.tree, &other));
    }

    #[test]
    fn a_single_term_produces_a_leaf_not_a_group() {
        let single = SeedIdentity {
            names: vec!["张三".to_owned()],
            emails: Vec::new(),
        };
        let rule = build_seed_personal_rule(&single).expect("personal seed");
        assert!(matches!(rule.tree.root, RuleNode::Field(_)));
    }

    #[test]
    fn short_names_and_short_local_parts_are_skipped() {
        let short = SeedIdentity {
            names: vec!["李".to_owned()],
            emails: vec!["ab@example.com".to_owned()],
        };
        // "李" is skipped (<2 compact chars) and "ab" (<3); the full address remains.
        let rule = build_seed_personal_rule(&short).expect("personal seed");
        assert!(matches!(rule.tree.root, RuleNode::Field(_)));

        let empty = SeedIdentity::default();
        assert!(matches!(
            build_seed_personal_rule(&empty),
            Err(SeedError::NoIdentity)
        ));
        assert!(!has_seed_identity(Some(&empty)));
        assert!(!has_seed_identity(None));
    }

    #[test]
    fn an_empty_profile_gets_only_the_broadcast_seed() {
        let entities = build_seed_entities(None).expect("entities");
        assert_eq!(entities.rules.len(), 1);
        assert_eq!(entities.rules[0].id, SEED_RULE_BROADCAST_ID);
        assert_eq!(entities.categories.len(), 1);
        assert_eq!(entities.categories[0].id, SEED_CATEGORY_BROADCAST_ID);
    }

    #[test]
    fn a_profile_gets_both_seeds_personal_first() {
        let entities = build_seed_entities(Some(&identity())).expect("entities");
        assert_eq!(entities.rules.len(), 2);
        assert_eq!(entities.rules[0].id, SEED_RULE_PERSONAL_ID);
        assert_eq!(entities.rules[0].order, 0);
        assert_eq!(entities.rules[1].id, SEED_RULE_BROADCAST_ID);
        assert_eq!(entities.rules[1].order, 1);
        assert_eq!(entities.categories.len(), 2);
        for rule in &entities.rules {
            let tree = RuleTree::from_wire(rule.tree.clone());
            validate_tree(&tree).expect("every seed tree validates");
        }
    }

    #[test]
    fn the_first_seed_pass_runs_at_most_once() {
        assert_eq!(
            plan_initial_seed(Some(&identity()), false)
                .expect("plan")
                .rules
                .len(),
            2
        );
        assert!(
            plan_initial_seed(Some(&identity()), true)
                .expect("plan")
                .rules
                .is_empty(),
            "a deleted seed must never be replayed once the marker exists"
        );
    }

    #[test]
    fn repeated_planning_is_idempotent() {
        let first = build_seed_entities(Some(&identity())).expect("entities");
        let second = build_seed_entities(Some(&identity())).expect("entities");
        assert_eq!(first, second);
    }

    #[test]
    fn personal_reconcile_covers_every_state() {
        let rule = build_seed_personal_rule(&identity()).expect("seed");
        let state = |tree: Option<RuleTree>, edited: bool, deleted: bool| SeedPersonalState {
            tree,
            edited,
            deleted,
        };

        assert!(matches!(
            plan_personal_reconcile(None, &state(None, false, false)),
            Ok(SeedPersonalPlan::Skip(SeedSkipReason::NoIdentity))
        ));
        assert!(matches!(
            plan_personal_reconcile(Some(&identity()), &state(None, false, true)),
            Ok(SeedPersonalPlan::Skip(SeedSkipReason::Deleted))
        ));
        assert!(matches!(
            plan_personal_reconcile(Some(&identity()), &state(None, true, false)),
            Ok(SeedPersonalPlan::Skip(SeedSkipReason::Edited))
        ));
        match plan_personal_reconcile(Some(&identity()), &state(None, false, false)) {
            Ok(SeedPersonalPlan::Create(created)) => assert_eq!(created.tree, rule.tree),
            other => panic!("expected create, got {other:?}"),
        }
        match plan_personal_reconcile(
            Some(&identity()),
            &state(Some(rule.tree.clone()), false, false),
        ) {
            Ok(SeedPersonalPlan::Skip(SeedSkipReason::Unchanged)) => {}
            other => panic!("expected unchanged, got {other:?}"),
        }

        let mut changed = identity();
        changed.names.push("San Zhang".to_owned());
        let target = build_seed_personal_rule(&changed).expect("seed");
        match plan_personal_reconcile(
            Some(&changed),
            &state(Some(rule.tree.clone()), false, false),
        ) {
            Ok(SeedPersonalPlan::Update(updated)) => assert_eq!(updated.tree, target.tree),
            other => panic!("expected update, got {other:?}"),
        }
    }

    #[test]
    fn both_seeds_are_pure_field_trees_with_zero_model_calls() {
        assert!(
            seed_semantic_expressions(None)
                .expect("expressions")
                .is_empty()
        );
        assert!(
            seed_semantic_expressions(Some(&identity()))
                .expect("expressions")
                .is_empty()
        );
    }

    #[test]
    fn seed_tree_json_is_canonical_and_versioned() {
        let seed = seed_broadcast_rule();
        let first = seed_tree_json(&seed.tree).expect("json");
        let second = seed_tree_json(&seed.tree).expect("json");
        assert_eq!(first, second);
        assert!(first.starts_with("{\"version\":1,\"root\":"), "{first}");
    }

    #[test]
    fn personal_seed_rule_is_recognised_by_id() {
        assert!(is_personal_seed_rule(SEED_RULE_PERSONAL_ID));
        assert!(!is_personal_seed_rule(SEED_RULE_BROADCAST_ID));
    }

    #[test]
    fn existing_number_values_still_hold_for_the_recipient_signal() {
        let mut many = email();
        many.to = (0..10)
            .map(|index| format!("to{index}@example.com"))
            .collect();
        let tree = seed_broadcast_rule().tree;
        assert!(evaluate(&tree, &many));
    }
}
