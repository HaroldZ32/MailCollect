//! Rule AST facade: typed re-exports, traversal, depth and the typed rejection.
//!
//! Port of `packages/core/src/rules/ast.ts`. The wire types live in
//! `mc_shared::rules`; the validated boundary (`parse_rule_tree` /
//! `serialize_rule_tree`) lives in [`crate::parse`].

use core::fmt;
use std::collections::HashSet;

pub use mc_shared::rules::{
    AndNode, DateBasis, DateRange, FieldLeaf, NotNode, OrNode, RULE_AST_VERSION,
    RULE_LAST_N_DAYS_MAX, RULE_LAST_N_DAYS_MIN, RULE_MAX_DEPTH, RuleField, RuleFieldKind,
    RuleIssue, RuleIssueCode, RuleNode, RuleOperator, RuleTree, RuleValue, RuleValueKind,
    SemanticLeaf,
};

/// 从树根出发的一段路径，与校验 issue 的 `path` 同形。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RulePathSegment {
    /// 对象字段名（`child` / `children` / `op` / `value` / `which` / `expr` / `kind`）。
    Key(&'static str),
    /// 数组下标（`children.0`）。
    Index(usize),
}

/// 把路径格式化为点分字符串：`children.0.op`；根节点为空串。
#[must_use]
pub fn format_path(path: &[RulePathSegment]) -> String {
    path.iter()
        .map(|segment| match segment {
            RulePathSegment::Key(key) => (*key).to_owned(),
            RulePathSegment::Index(index) => index.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// 类型化解析错误：调用方需要「不吞掉」非法规则时使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleTreeError {
    issues: Vec<RuleIssue>,
}

impl RuleTreeError {
    /// 由类型化 issue 构造（顺序即发现顺序）。
    #[must_use]
    pub fn new(issues: Vec<RuleIssue>) -> Self {
        Self { issues }
    }

    /// 全部 issue。
    #[must_use]
    pub fn issues(&self) -> &[RuleIssue] {
        &self.issues
    }

    /// 取出 issue 列表。
    #[must_use]
    pub fn into_issues(self) -> Vec<RuleIssue> {
        self.issues
    }
}

impl fmt::Display for RuleTreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.issues.is_empty() {
            return f.write_str("规则条件树非法");
        }
        f.write_str("规则条件树非法：")?;
        for (index, issue) in self.issues.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            let path = if issue.path.is_empty() {
                "<root>"
            } else {
                issue.path.as_str()
            };
            write!(f, "{path}: {} {}", issue.code, issue.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for RuleTreeError {}

/// 逻辑嵌套深度：AND/OR/NOT 计 1，叶子计 0。
#[must_use]
pub fn rule_depth(tree: &RuleTree) -> u8 {
    tree.depth()
}

/// 深度优先遍历；`path` 与校验 issue 的路径同形，`logical_depth` 只数逻辑节点。
pub fn walk_rule_tree(tree: &RuleTree, mut visit: impl FnMut(&RuleNode, &[RulePathSegment], u8)) {
    walk_node(&tree.root, &mut Vec::new(), 0, &mut visit);
}

fn walk_node(
    node: &RuleNode,
    path: &mut Vec<RulePathSegment>,
    logical_depth: u8,
    visit: &mut impl FnMut(&RuleNode, &[RulePathSegment], u8),
) {
    visit(node, path, logical_depth);
    match node {
        RuleNode::Field(_) | RuleNode::Semantic(_) => {}
        RuleNode::Not(node) => {
            path.push(RulePathSegment::Key("child"));
            walk_node(&node.child, path, logical_depth.saturating_add(1), visit);
            path.pop();
        }
        RuleNode::And(node) => walk_children(&node.children, path, logical_depth, visit),
        RuleNode::Or(node) => walk_children(&node.children, path, logical_depth, visit),
    }
}

fn walk_children(
    children: &[RuleNode],
    path: &mut Vec<RulePathSegment>,
    logical_depth: u8,
    visit: &mut impl FnMut(&RuleNode, &[RulePathSegment], u8),
) {
    path.push(RulePathSegment::Key("children"));
    for (index, child) in children.iter().enumerate() {
        path.push(RulePathSegment::Index(index));
        walk_node(child, path, logical_depth.saturating_add(1), visit);
        path.pop();
    }
    path.pop();
}

/// 收集树里的语义叶子表达式，按首次出现顺序去重。
///
/// 归一化只压缩空白并去首尾空白；冻结 v1.1 的 NFKC 归一由
/// `mc_rules::normalize` 提供，本门面不引入第二个 Unicode 实现。
#[must_use]
pub fn collect_semantic_expressions(tree: &RuleTree) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut expressions = Vec::new();
    walk_rule_tree(tree, |node, _, _| {
        if let RuleNode::Semantic(leaf) = node {
            let expr = normalize_semantic_expression(&leaf.expr);
            if !expr.is_empty() && seen.insert(expr.clone()) {
                expressions.push(expr);
            }
        }
    });
    expressions
}

/// 树里是否含语义叶子（纯字段/纯日期规则为 false，决定是否调用模型）。
#[must_use]
pub fn has_semantic_leaf(tree: &RuleTree) -> bool {
    let mut found = false;
    walk_rule_tree(tree, |node, _, _| {
        if matches!(node, RuleNode::Semantic(_)) {
            found = true;
        }
    });
    found
}

/// 语义表达式比较用的归一形态：NFKC 之外的空白归一（压缩并去首尾空白）。
#[must_use]
pub fn normalize_semantic_expression(expr: &str) -> String {
    expr.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 该 issue code 是否属于叶子级错误（而非结构错误）。
#[must_use]
pub fn is_leaf_issue(code: RuleIssueCode) -> bool {
    matches!(
        code,
        RuleIssueCode::OperatorNotAllowed
            | RuleIssueCode::ValueMissing
            | RuleIssueCode::ValueTypeMismatch
            | RuleIssueCode::EmptySemanticExpression
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(field: RuleField, op: RuleOperator) -> RuleNode {
        RuleNode::Field(FieldLeaf {
            field,
            op,
            value: None,
            which: None,
        })
    }

    fn semantic(expr: &str) -> RuleNode {
        RuleNode::Semantic(SemanticLeaf {
            expr: expr.to_owned(),
        })
    }

    fn sample_tree() -> RuleTree {
        RuleTree::new(RuleNode::And(AndNode {
            children: vec![
                field(RuleField::Subject, RuleOperator::Contains),
                RuleNode::Not(NotNode {
                    child: Box::new(RuleNode::Or(OrNode {
                        children: vec![semantic("正文在催进度"), semantic("提到项目 X")],
                    })),
                }),
            ],
        }))
    }

    #[test]
    fn walk_reports_paths_and_logical_depth() {
        let tree = sample_tree();
        let mut visited = Vec::new();
        walk_rule_tree(&tree, |node, path, depth| {
            visited.push((
                format_path(path),
                depth,
                matches!(node, RuleNode::Semantic(_)),
            ));
        });
        assert_eq!(
            visited,
            vec![
                (String::new(), 0, false),
                ("children.0".to_owned(), 1, false),
                ("children.1".to_owned(), 1, false),
                ("children.1.child".to_owned(), 2, false),
                ("children.1.child.children.0".to_owned(), 3, true),
                ("children.1.child.children.1".to_owned(), 3, true),
            ]
        );
        assert_eq!(rule_depth(&tree), 3);
        assert_eq!(format_path(&[]), "");
    }

    #[test]
    fn semantic_leaves_are_collected_once_in_order() {
        let tree = RuleTree::new(RuleNode::Or(OrNode {
            children: vec![
                semantic("正文在催进度"),
                semantic("  正文在催进度  "),
                semantic("提到项目 X"),
                semantic("正文在催进度"),
            ],
        }));
        assert_eq!(
            collect_semantic_expressions(&tree),
            vec!["正文在催进度".to_owned(), "提到项目 X".to_owned()]
        );
        assert!(has_semantic_leaf(&tree));
        assert!(!has_semantic_leaf(&RuleTree::new(field(
            RuleField::Subject,
            RuleOperator::Contains
        ))));
        assert_eq!(
            normalize_semantic_expression("  正文\n在催\t进度 "),
            "正文 在催 进度"
        );
    }

    #[test]
    fn leaf_issue_classification_matches_the_spec() {
        assert!(is_leaf_issue(RuleIssueCode::OperatorNotAllowed));
        assert!(is_leaf_issue(RuleIssueCode::ValueMissing));
        assert!(is_leaf_issue(RuleIssueCode::ValueTypeMismatch));
        assert!(is_leaf_issue(RuleIssueCode::EmptySemanticExpression));
        assert!(!is_leaf_issue(RuleIssueCode::DepthExceeded));
        assert!(!is_leaf_issue(RuleIssueCode::EmptyGroup));
        assert!(!is_leaf_issue(RuleIssueCode::InvalidShape));
        assert!(!is_leaf_issue(RuleIssueCode::UnsupportedVersion));
    }

    #[test]
    fn error_renders_path_code_and_message() {
        let error = RuleTreeError::new(vec![
            RuleIssue::new(
                "children.0.op",
                RuleIssueCode::OperatorNotAllowed,
                "字段 subject 不支持操作符 gt",
            ),
            RuleIssue::new("", RuleIssueCode::DepthExceeded, "太深"),
        ]);
        let text = error.to_string();
        assert!(
            text.contains("children.0.op: operator_not_allowed"),
            "{text}"
        );
        assert!(text.contains("<root>: depth_exceeded"), "{text}");
        assert_eq!(error.issues().len(), 2);
        assert_eq!(error.into_issues().len(), 2);
        assert_eq!(RuleTreeError::new(Vec::new()).to_string(), "规则条件树非法");
    }
}
