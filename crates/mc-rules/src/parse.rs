//! Parser from JSON into the rule AST: shape, semantics and deterministic
//! serialization.
//!
//! Port of the validated boundary in `packages/shared/src/rules.ts`
//! (`parseRuleTree` / `validateRuleTree` / `serializeRuleTree`).
//!
//! Two serialized shapes exist, deliberately separated (API contract R15):
//!
//! - **Wire** (HTTP): the bare v1.1 node union, exactly as
//!   `packages/shared/src/rules.ts` defines `RuleTree`. Use
//!   [`serialize_wire_rule_tree`] (validated) or [`RuleTree::to_wire`].
//! - **Storage** (DB tree JSON / seed hash): the versioned envelope
//!   `{ "version": 1, "root": { .. } }`, which is what makes C3's "AST version
//!   bump with no DB migration" true. Use [`serialize_rule_tree`] (validated).
//!
//! [`parse_rule_tree`] and [`parse_rule_tree_json`] accept **both** shapes; a
//! bare node is interpreted as the current AST version, the envelope keeps its
//! version for the storage read path.
//!
//! Every rejection is a [`RuleTreeError`] carrying typed [`RuleIssue`]s with a
//! dotted path; there is no panic and no half-built tree. Serialization is
//! canonical: struct field order is fixed by the type definitions and optional
//! values are omitted, so the same tree always produces byte-identical text.
//!
//! Semantic rules: depth counts only AND/OR/NOT (leaves are 0, limit
//! [`RULE_MAX_DEPTH`]); a field leaf must use an operator its field allows; the
//! operator determines the value kind (`exists` / `isTrue` / relative dates take
//! no value); dates are `YYYY-MM-DD` or RFC3339; AND/OR need at least one child;
//! a semantic expression needs at least two non-blank characters.

use serde_json::{Map, Value};

use crate::ast::{
    AndNode, DateBasis, DateRange, FieldLeaf, NotNode, OrNode, RULE_AST_VERSION,
    RULE_LAST_N_DAYS_MAX, RULE_LAST_N_DAYS_MIN, RULE_MAX_DEPTH, RuleField, RuleIssue,
    RuleIssueCode, RuleNode, RuleOperator, RulePathSegment, RuleTree, RuleTreeError, RuleValue,
    RuleValueKind, SemanticLeaf, format_path,
};

type Path = Vec<RulePathSegment>;

/// 校验未知 JSON；永不 panic，非法输入返回全部类型化 issue。
///
/// # Errors
///
/// 返回 [`RuleTreeError`]，其 `issues` 按发现顺序列出全部问题。
pub fn validate_rule_tree(input: &Value) -> Result<RuleTree, RuleTreeError> {
    parse_rule_tree(input)
}

/// 解析 = 校验（wire 形态就是 JSON 树；括号由树结构表达）。
///
/// # Errors
///
/// 返回 [`RuleTreeError`]，其 `issues` 按发现顺序列出全部问题。
pub fn parse_rule_tree(input: &Value) -> Result<RuleTree, RuleTreeError> {
    let mut issues = Vec::new();
    let (version, root_value) = split_document(input, &mut issues);
    let mut root = None;
    if let Some(root_value) = root_value {
        root = parse_node(root_value, &mut Path::new(), &mut issues);
    }
    if !issues.is_empty() {
        return Err(RuleTreeError::new(issues));
    }
    let Some(root) = root else {
        return Err(RuleTreeError::new(vec![RuleIssue::new(
            "",
            RuleIssueCode::InvalidShape,
            "条件树缺少根节点",
        )]));
    };
    let tree = RuleTree { version, root };
    inspect_tree(&tree, &mut issues);
    if issues.is_empty() {
        Ok(tree)
    } else {
        Err(RuleTreeError::new(issues))
    }
}

/// 从 JSON 文本解析；语法错误同样变成类型化 issue（`invalid_shape`）。
///
/// # Errors
///
/// 返回 [`RuleTreeError`]：JSON 语法错误或语义校验失败。
pub fn parse_rule_tree_json(json: &str) -> Result<RuleTree, RuleTreeError> {
    let value: Value = serde_json::from_str(json).map_err(|error| {
        RuleTreeError::new(vec![RuleIssue::new(
            "",
            RuleIssueCode::InvalidShape,
            format!("JSON 解析失败：{error}"),
        )])
    })?;
    parse_rule_tree(&value)
}

/// 校验后序列化为**存储形态**：`{"version":1,"root":{..}}`（DB tree JSON 与
/// seed 哈希用）。HTTP wire 用裸节点（[`serialize_wire_rule_tree`] / [`RuleTree::to_wire`]）。
///
/// # Errors
///
/// 返回 [`RuleTreeError`]：树不满足语义约束（含不支持的版本）。
pub fn serialize_rule_tree(tree: &RuleTree) -> Result<String, RuleTreeError> {
    let mut issues = Vec::new();
    inspect_tree(tree, &mut issues);
    if !issues.is_empty() {
        return Err(RuleTreeError::new(issues));
    }
    serde_json::to_string(tree).map_err(|error| {
        RuleTreeError::new(vec![RuleIssue::new(
            "",
            RuleIssueCode::InvalidShape,
            format!("条件树序列化失败：{error}"),
        )])
    })
}

/// 解析 **wire JSON**：裸 v1.1 节点（HTTP 输入）或版本化信封（存储读取路径）。
///
/// 与 [`parse_rule_tree_json`] 等价；这个显式名字用于表达「wire 输入」的调用意图。
///
/// # Errors
///
/// 返回 [`RuleTreeError`]：JSON 语法错误或语义校验失败。
pub fn from_wire_json(json: &str) -> Result<RuleTree, RuleTreeError> {
    parse_rule_tree_json(json)
}

/// 校验后序列化为 **wire 形态**：裸 v1.1 节点 JSON（HTTP 契约 R15），不带版本信封。
///
/// # Errors
///
/// 返回 [`RuleTreeError`]：树不满足语义约束（含不支持的版本）。
pub fn serialize_wire_rule_tree(tree: &RuleTree) -> Result<String, RuleTreeError> {
    let mut issues = Vec::new();
    inspect_tree(tree, &mut issues);
    if !issues.is_empty() {
        return Err(RuleTreeError::new(issues));
    }
    serde_json::to_string(&tree.to_wire()).map_err(|error| {
        RuleTreeError::new(vec![RuleIssue::new(
            "",
            RuleIssueCode::InvalidShape,
            format!("条件树序列化失败：{error}"),
        )])
    })
}

/// 拆出文档版本与根节点；裸节点视为 version 1（冻结 v1.1 wire 兼容）。
fn split_document<'a>(input: &'a Value, issues: &mut Vec<RuleIssue>) -> (u16, Option<&'a Value>) {
    let Some(map) = input.as_object() else {
        issues.push(RuleIssue::new(
            "",
            RuleIssueCode::InvalidShape,
            "条件树必须是 JSON 对象",
        ));
        return (RULE_AST_VERSION, None);
    };
    // 文档带 version 或（无 kind 的）root；其余对象按冻结 v1.1 的裸节点处理。
    let looks_like_document =
        map.contains_key("version") || (map.contains_key("root") && !map.contains_key("kind"));
    if !looks_like_document {
        return (RULE_AST_VERSION, Some(input));
    }

    let mut version = RULE_AST_VERSION;
    match map.get("version") {
        None => issues.push(RuleIssue::new(
            "version",
            RuleIssueCode::InvalidShape,
            "条件树文档缺少 version",
        )),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) => match u16::try_from(value) {
                Ok(parsed) => version = parsed,
                Err(_) => issues.push(RuleIssue::new(
                    "version",
                    RuleIssueCode::UnsupportedVersion,
                    format!("不支持的条件树版本 {value}（当前 {RULE_AST_VERSION}）"),
                )),
            },
            None => issues.push(RuleIssue::new(
                "version",
                RuleIssueCode::InvalidShape,
                "version 必须是非负整数",
            )),
        },
        Some(_) => issues.push(RuleIssue::new(
            "version",
            RuleIssueCode::InvalidShape,
            "version 必须是整数",
        )),
    }
    let root = map.get("root");
    if root.is_none() {
        issues.push(RuleIssue::new(
            "root",
            RuleIssueCode::InvalidShape,
            "条件树文档缺少 root 节点",
        ));
    }
    (version, root)
}

/// 形状解析：只保证「长得对」，语义检查交给 [`inspect_tree`]。
fn parse_node(raw: &Value, path: &mut Path, issues: &mut Vec<RuleIssue>) -> Option<RuleNode> {
    let Some(map) = raw.as_object() else {
        push_issue(
            issues,
            path,
            RuleIssueCode::InvalidShape,
            "节点必须是 JSON 对象",
        );
        return None;
    };
    let Some(kind) = map.get("kind").and_then(Value::as_str) else {
        push_issue(
            issues,
            &path_with(path, RulePathSegment::Key("kind")),
            RuleIssueCode::InvalidShape,
            "节点缺少字符串 kind",
        );
        return None;
    };
    match kind {
        "field" => parse_field_leaf(map, path, issues).map(RuleNode::Field),
        "semantic" => parse_semantic_leaf(map, path, issues).map(RuleNode::Semantic),
        "and" => {
            parse_children(map, path, issues).map(|children| RuleNode::And(AndNode { children }))
        }
        "or" => parse_children(map, path, issues).map(|children| RuleNode::Or(OrNode { children })),
        "not" => parse_not_node(map, path, issues).map(RuleNode::Not),
        other => {
            push_issue(
                issues,
                &path_with(path, RulePathSegment::Key("kind")),
                RuleIssueCode::InvalidShape,
                format!("未知的节点类型 {other}"),
            );
            None
        }
    }
}

fn parse_field_leaf(
    map: &Map<String, Value>,
    path: &Path,
    issues: &mut Vec<RuleIssue>,
) -> Option<FieldLeaf> {
    let before = issues.len();

    let field = match map.get("field").and_then(Value::as_str) {
        Some(wire) => match RuleField::from_wire(wire) {
            Some(field) => Some(field),
            None => {
                push_issue(
                    issues,
                    &path_with(path, RulePathSegment::Key("field")),
                    RuleIssueCode::InvalidShape,
                    format!("未知字段 {wire}"),
                );
                None
            }
        },
        None => {
            push_issue(
                issues,
                &path_with(path, RulePathSegment::Key("field")),
                RuleIssueCode::InvalidShape,
                "field 必须是字符串",
            );
            None
        }
    };

    let op = match map.get("op").and_then(Value::as_str) {
        Some(wire) => match RuleOperator::from_wire(wire) {
            Some(op) => Some(op),
            None => {
                push_issue(
                    issues,
                    &path_with(path, RulePathSegment::Key("op")),
                    RuleIssueCode::InvalidShape,
                    format!("未知操作符 {wire}"),
                );
                None
            }
        },
        None => {
            push_issue(
                issues,
                &path_with(path, RulePathSegment::Key("op")),
                RuleIssueCode::InvalidShape,
                "op 必须是字符串",
            );
            None
        }
    };

    let value = match map.get("value") {
        None => None,
        Some(raw_value) => match parse_value(raw_value) {
            Some(parsed) => Some(parsed),
            None => {
                push_issue(
                    issues,
                    &path_with(path, RulePathSegment::Key("value")),
                    RuleIssueCode::InvalidShape,
                    "操作符值形状非法（字符串/数字/布尔/字符串数组/{from,to}）",
                );
                None
            }
        },
    };

    let which = match map.get("which") {
        None => None,
        Some(Value::String(wire)) => match wire.as_str() {
            "sent" => Some(DateBasis::Sent),
            "received" => Some(DateBasis::Received),
            other => {
                push_issue(
                    issues,
                    &path_with(path, RulePathSegment::Key("which")),
                    RuleIssueCode::InvalidShape,
                    format!("未知的日期基准 {other}"),
                );
                None
            }
        },
        Some(_) => {
            push_issue(
                issues,
                &path_with(path, RulePathSegment::Key("which")),
                RuleIssueCode::InvalidShape,
                "which 必须是字符串",
            );
            None
        }
    };

    if issues.len() > before {
        return None;
    }
    let (Some(field), Some(op)) = (field, op) else {
        return None;
    };
    Some(FieldLeaf {
        field,
        op,
        value,
        which,
    })
}

fn parse_semantic_leaf(
    map: &Map<String, Value>,
    path: &Path,
    issues: &mut Vec<RuleIssue>,
) -> Option<SemanticLeaf> {
    match map.get("expr").and_then(Value::as_str) {
        Some(expr) => Some(SemanticLeaf {
            expr: expr.to_owned(),
        }),
        None => {
            push_issue(
                issues,
                &path_with(path, RulePathSegment::Key("expr")),
                RuleIssueCode::InvalidShape,
                "expr 必须是字符串",
            );
            None
        }
    }
}

fn parse_children(
    map: &Map<String, Value>,
    path: &Path,
    issues: &mut Vec<RuleIssue>,
) -> Option<Vec<RuleNode>> {
    let Some(raw_children) = map.get("children") else {
        push_issue(
            issues,
            &path_with(path, RulePathSegment::Key("children")),
            RuleIssueCode::InvalidShape,
            "分组缺少 children 数组",
        );
        return None;
    };
    let Some(items) = raw_children.as_array() else {
        push_issue(
            issues,
            &path_with(path, RulePathSegment::Key("children")),
            RuleIssueCode::InvalidShape,
            "children 必须是数组",
        );
        return None;
    };
    let mut children = Vec::with_capacity(items.len());
    let mut failed = false;
    for (index, item) in items.iter().enumerate() {
        let mut child_path = path_with(path, RulePathSegment::Key("children"));
        child_path.push(RulePathSegment::Index(index));
        match parse_node(item, &mut child_path, issues) {
            Some(child) => children.push(child),
            None => failed = true,
        }
    }
    if failed { None } else { Some(children) }
}

fn parse_not_node(
    map: &Map<String, Value>,
    path: &Path,
    issues: &mut Vec<RuleIssue>,
) -> Option<NotNode> {
    let Some(raw_child) = map.get("child") else {
        push_issue(
            issues,
            &path_with(path, RulePathSegment::Key("child")),
            RuleIssueCode::InvalidShape,
            "not 节点缺少 child",
        );
        return None;
    };
    let mut child_path = path_with(path, RulePathSegment::Key("child"));
    let child = parse_node(raw_child, &mut child_path, issues)?;
    Some(NotNode {
        child: Box::new(child),
    })
}

/// 把 JSON 值解析成冻结 spec 的联合形态；不匹配返回 `None`（调用方给 issue）。
fn parse_value(raw: &Value) -> Option<RuleValue> {
    match raw {
        Value::String(text) => Some(RuleValue::String(text.clone())),
        Value::Number(number) => Some(RuleValue::Number(number.clone())),
        Value::Bool(flag) => Some(RuleValue::Bool(*flag)),
        Value::Array(items) => {
            let mut texts = Vec::with_capacity(items.len());
            for item in items {
                texts.push(item.as_str()?.to_owned());
            }
            Some(RuleValue::StringList(texts))
        }
        Value::Object(map) => {
            let from = map.get("from")?.as_str()?;
            let to = map.get("to")?.as_str()?;
            Some(RuleValue::DateRange(DateRange {
                from: from.to_owned(),
                to: to.to_owned(),
            }))
        }
        Value::Null => None,
    }
}

/// 语义检查：版本、深度、操作符/值、空分组与空语义表达式。
fn inspect_tree(tree: &RuleTree, issues: &mut Vec<RuleIssue>) {
    if tree.version != RULE_AST_VERSION {
        issues.push(RuleIssue::new(
            "version",
            RuleIssueCode::UnsupportedVersion,
            format!(
                "不支持的条件树版本 {}（当前 {RULE_AST_VERSION}）",
                tree.version
            ),
        ));
    }
    inspect_node(&tree.root, &mut Path::new(), 0, issues);
}

fn inspect_node(node: &RuleNode, path: &mut Path, logical_depth: u8, issues: &mut Vec<RuleIssue>) {
    match node {
        RuleNode::Field(leaf) => inspect_field_leaf(leaf, path, issues),
        RuleNode::Semantic(leaf) => {
            if leaf.expr.trim().chars().count() < 2 {
                push_issue(
                    issues,
                    &path_with(path, RulePathSegment::Key("expr")),
                    RuleIssueCode::EmptySemanticExpression,
                    "语义叶子需要一句自然语言条件",
                );
            }
        }
        RuleNode::Not(node) => {
            let depth = logical_depth.saturating_add(1);
            if depth > RULE_MAX_DEPTH {
                push_issue(
                    issues,
                    &path_with(path, RulePathSegment::Key("kind")),
                    RuleIssueCode::DepthExceeded,
                    format!("条件树嵌套深度 {depth} 超过上限 {RULE_MAX_DEPTH}"),
                );
                return;
            }
            path.push(RulePathSegment::Key("child"));
            inspect_node(&node.child, path, depth, issues);
            path.pop();
        }
        RuleNode::And(node) => inspect_group(&node.children, "AND", path, logical_depth, issues),
        RuleNode::Or(node) => inspect_group(&node.children, "OR", path, logical_depth, issues),
    }
}

fn inspect_group(
    children: &[RuleNode],
    label: &str,
    path: &mut Path,
    logical_depth: u8,
    issues: &mut Vec<RuleIssue>,
) {
    if children.is_empty() {
        push_issue(
            issues,
            &path_with(path, RulePathSegment::Key("children")),
            RuleIssueCode::EmptyGroup,
            format!("{label} 分组至少需要一个子条件"),
        );
        return;
    }
    let depth = logical_depth.saturating_add(1);
    if depth > RULE_MAX_DEPTH {
        push_issue(
            issues,
            &path_with(path, RulePathSegment::Key("kind")),
            RuleIssueCode::DepthExceeded,
            format!("条件树嵌套深度 {depth} 超过上限 {RULE_MAX_DEPTH}"),
        );
        return;
    }
    path.push(RulePathSegment::Key("children"));
    for (index, child) in children.iter().enumerate() {
        path.push(RulePathSegment::Index(index));
        inspect_node(child, path, depth, issues);
        path.pop();
    }
    path.pop();
}

fn inspect_field_leaf(leaf: &FieldLeaf, path: &Path, issues: &mut Vec<RuleIssue>) {
    if !leaf.field.allowed_ops().contains(&leaf.op) {
        push_issue(
            issues,
            &path_with(path, RulePathSegment::Key("op")),
            RuleIssueCode::OperatorNotAllowed,
            format!("字段 {} 不支持操作符 {}", leaf.field, leaf.op),
        );
        return;
    }
    if leaf.which.is_some() && leaf.field != RuleField::Date {
        push_issue(
            issues,
            &path_with(path, RulePathSegment::Key("which")),
            RuleIssueCode::InvalidShape,
            "which 只能用于 date 字段",
        );
    }

    let value_path = path_with(path, RulePathSegment::Key("value"));
    match leaf.op.value_kind() {
        RuleValueKind::None => {
            if leaf.value.is_some() {
                push_issue(
                    issues,
                    &value_path,
                    RuleIssueCode::ValueTypeMismatch,
                    format!("操作符 {} 不接受值", leaf.op),
                );
            }
        }
        kind => {
            let Some(value) = &leaf.value else {
                push_issue(
                    issues,
                    &value_path,
                    RuleIssueCode::ValueMissing,
                    format!("操作符 {} 需要一个值", leaf.op),
                );
                return;
            };
            if let Some(message) = value_mismatch(kind, value) {
                push_issue(
                    issues,
                    &value_path,
                    RuleIssueCode::ValueTypeMismatch,
                    format!("操作符 {} {message}", leaf.op),
                );
            } else if leaf.op == RuleOperator::LastNDays && !last_n_days_in_range(value) {
                push_issue(
                    issues,
                    &value_path,
                    RuleIssueCode::ValueTypeMismatch,
                    format!(
                        "操作符 last_n_days 需要 {RULE_LAST_N_DAYS_MIN}..={RULE_LAST_N_DAYS_MAX} 的整数"
                    ),
                );
            }
        }
    }
}

/// C3：`last_n_days` 的 N 是 `1..=3650` 的整数；AST 是唯一校验边界。
fn last_n_days_in_range(value: &RuleValue) -> bool {
    match value {
        RuleValue::Number(number) => number
            .as_u64()
            .is_some_and(|count| (RULE_LAST_N_DAYS_MIN..=RULE_LAST_N_DAYS_MAX).contains(&count)),
        RuleValue::String(_)
        | RuleValue::Bool(_)
        | RuleValue::StringList(_)
        | RuleValue::DateRange(_) => false,
    }
}

/// 值是否符合操作符要求的类别；`None` 表示合法。
fn value_mismatch(kind: RuleValueKind, value: &RuleValue) -> Option<&'static str> {
    match kind {
        RuleValueKind::None => Some("不接受值"),
        RuleValueKind::String => match value {
            RuleValue::String(text) if !text.trim().is_empty() => None,
            _ => Some("需要非空字符串"),
        },
        RuleValueKind::Number => match value {
            RuleValue::Number(_) => None,
            _ => Some("需要数字"),
        },
        RuleValueKind::Date => match value {
            RuleValue::String(text) if is_valid_date_literal(text) => None,
            _ => Some("需要 ISO 日期字符串"),
        },
        RuleValueKind::StringList => match value {
            RuleValue::StringList(items)
                if !items.is_empty() && items.iter().all(|item| !item.trim().is_empty()) =>
            {
                None
            }
            _ => Some("需要非空字符串列表"),
        },
        RuleValueKind::DateRange => match value {
            RuleValue::DateRange(range)
                if is_valid_date_literal(&range.from) && is_valid_date_literal(&range.to) =>
            {
                None
            }
            _ => Some("需要 { from, to } 两个 ISO 日期"),
        },
    }
}

/// 日期字面量：`YYYY-MM-DD` 或 RFC3339（按需求 C3 冻结）。
fn is_valid_date_literal(value: &str) -> bool {
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
        || chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

fn push_issue(
    issues: &mut Vec<RuleIssue>,
    path: &[RulePathSegment],
    code: RuleIssueCode,
    message: impl Into<String>,
) {
    issues.push(RuleIssue::new(format_path(path), code, message));
}

fn path_with(path: &[RulePathSegment], segment: RulePathSegment) -> Path {
    let mut next = path.to_vec();
    next.push(segment);
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(input: &Value) -> Result<RuleTree, RuleTreeError> {
        parse_rule_tree(input)
    }

    fn codes(error: &RuleTreeError) -> Vec<RuleIssueCode> {
        error.issues().iter().map(|issue| issue.code).collect()
    }

    fn leaf(field: &str, op: &str, value: Option<Value>) -> Value {
        let mut node = json!({"kind": "field", "field": field, "op": op});
        if let Some(value) = value {
            node["value"] = value;
        }
        node
    }

    fn value_for(kind: RuleValueKind) -> Option<Value> {
        match kind {
            RuleValueKind::None => None,
            RuleValueKind::String => Some(json!("x")),
            RuleValueKind::Number => Some(json!(1)),
            RuleValueKind::Date => Some(json!("2026-11-12")),
            RuleValueKind::StringList => Some(json!(["a", "b"])),
            RuleValueKind::DateRange => Some(json!({"from": "2026-11-01", "to": "2026-11-30"})),
        }
    }

    fn nested_not(depth: usize) -> Value {
        let mut node = leaf("subject", "contains", Some(json!("x")));
        for _ in 0..depth {
            node = json!({"kind": "not", "child": node});
        }
        node
    }

    #[test]
    fn round_trip_is_deterministic_and_canonical() {
        let input = json!({
            "version": 1,
            "root": {
                "kind": "and",
                "children": [
                    {
                        "kind": "field",
                        "field": "date",
                        "op": "between",
                        "value": {"from": "2026-11-01", "to": "2026-11-30"},
                        "which": "received"
                    },
                    {"kind": "not", "child": leaf("subject", "wholeWord", Some(json!("Li")))},
                    {
                        "kind": "or",
                        "children": [
                            {"kind": "semantic", "expr": "正文在催进度"},
                            leaf("hasAttachments", "isTrue", None)
                        ]
                    }
                ]
            }
        });
        let tree = parse(&input).expect("valid tree");
        let first = serialize_rule_tree(&tree).expect("serializes");
        let reparsed = parse_rule_tree_json(&first).expect("reparsed");
        assert_eq!(reparsed, tree);
        let second = serialize_rule_tree(&reparsed).expect("serializes");
        assert_eq!(first, second);
        assert!(first.starts_with(r#"{"version":1,"root":{"kind":"and","children":["#));
        assert!(!first.contains("null"), "{first}");
    }

    #[test]
    fn legacy_bare_node_is_accepted_as_version_one() {
        let tree = parse(&leaf("from", "equals", Some(json!("a@b.c")))).expect("legacy tree");
        assert_eq!(tree.version, RULE_AST_VERSION);
        assert_eq!(
            serialize_rule_tree(&tree).expect("serializes"),
            r#"{"version":1,"root":{"kind":"field","field":"from","op":"equals","value":"a@b.c"}}"#
        );
    }

    #[test]
    fn canonical_order_ignores_input_key_order() {
        let shuffled = json!({"op": "equals", "value": "a@b.c", "field": "from", "kind": "field"});
        let canonical =
            r#"{"version":1,"root":{"kind":"field","field":"from","op":"equals","value":"a@b.c"}}"#;
        assert_eq!(
            serialize_rule_tree(&parse(&shuffled).expect("parses")).expect("serializes"),
            canonical
        );
    }

    #[test]
    fn depth_eight_is_accepted_and_nine_is_rejected() {
        let accepted = parse(&nested_not(8)).expect("depth 8 accepted");
        assert_eq!(accepted.depth(), 8);
        let error = parse(&nested_not(9)).expect_err("depth 9 rejected");
        assert_eq!(codes(&error), vec![RuleIssueCode::DepthExceeded]);
        assert_eq!(
            error.issues()[0].path,
            format!("{}kind", "child.".repeat(8))
        );
    }

    #[test]
    fn empty_groups_are_rejected_but_single_child_groups_are_not() {
        let error = parse(&json!({"kind": "and", "children": []})).expect_err("empty and");
        assert_eq!(codes(&error), vec![RuleIssueCode::EmptyGroup]);
        assert_eq!(error.issues()[0].path, "children");
        let error = parse(&json!({"kind": "or", "children": []})).expect_err("empty or");
        assert_eq!(codes(&error), vec![RuleIssueCode::EmptyGroup]);
        parse(&json!({"kind": "and", "children": [leaf("subject", "contains", Some(json!("x")))]}))
            .expect("single child is legal");
    }

    #[test]
    fn operator_must_be_allowed_for_the_field() {
        let error = parse(&leaf("subject", "gt", Some(json!(3)))).expect_err("gt on subject");
        assert_eq!(codes(&error), vec![RuleIssueCode::OperatorNotAllowed]);
        assert_eq!(error.issues()[0].path, "op");
        let error = parse(&leaf("attachmentSize", "contains", Some(json!("x"))))
            .expect_err("contains on attachmentSize");
        assert_eq!(codes(&error), vec![RuleIssueCode::OperatorNotAllowed]);
        parse(&leaf("attachmentSize", "gte", Some(json!(1024)))).expect("gte on attachmentSize");
    }

    #[test]
    fn value_presence_and_kind_are_checked_per_operator() {
        let error = parse(&leaf("subject", "contains", None)).expect_err("missing value");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueMissing]);
        assert_eq!(error.issues()[0].path, "value");

        let error = parse(&leaf("subject", "equals", Some(json!(5)))).expect_err("number value");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
        let error = parse(&leaf("subject", "equals", Some(json!("   ")))).expect_err("blank value");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
        let error = parse(&leaf("subject", "in", Some(json!([])))).expect_err("empty list");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
        let error = parse(&leaf("subject", "in", Some(json!(["a", ""])))).expect_err("blank item");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
        let error =
            parse(&leaf("subject", "exists", Some(json!("x")))).expect_err("value on exists");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
        let error = parse(&leaf("hasAttachments", "isTrue", Some(json!(true))))
            .expect_err("value on isTrue");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
        let error =
            parse(&leaf("date", "today", Some(json!("2026-11-12")))).expect_err("value on today");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
        let error = parse(&leaf("date", "last_n_days", Some(json!("7")))).expect_err("string N");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);

        parse(&leaf("subject", "in", Some(json!(["a", "b"])))).expect("in list");
        parse(&leaf("attachmentSize", "gte", Some(json!(0)))).expect("numeric gte");
        parse(&leaf("date", "last_n_days", Some(json!(7)))).expect("numeric N");
        parse(&leaf("hasAttachments", "isTrue", None)).expect("isTrue");
        parse(&leaf("date", "today", None)).expect("today");
    }

    #[test]
    fn date_literals_are_iso_or_rfc3339() {
        for literal in [
            "2026-11-12",
            "2026-11-12T10:00:00+08:00",
            "2026-11-12T02:00:00Z",
        ] {
            parse(&leaf("date", "on", Some(json!(literal)))).expect("valid literal");
        }
        for literal in ["2026-13-01", "not-a-date", "2026-11-12 10:00", ""] {
            let error = parse(&leaf("date", "on", Some(json!(literal)))).expect_err("bad literal");
            assert_eq!(
                codes(&error),
                vec![RuleIssueCode::ValueTypeMismatch],
                "{literal}"
            );
        }
        let error = parse(&leaf(
            "date",
            "between",
            Some(json!({"from": "2026-11-01", "to": "nope"})),
        ))
        .expect_err("bad range endpoint");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
    }

    #[test]
    fn which_is_only_valid_on_the_date_field() {
        parse(&json!({
            "kind": "field",
            "field": "date",
            "op": "on",
            "value": "2026-11-12",
            "which": "received"
        }))
        .expect("which on date");
        let error = parse(&json!({
            "kind": "field",
            "field": "subject",
            "op": "equals",
            "value": "x",
            "which": "sent"
        }))
        .expect_err("which off date");
        assert_eq!(codes(&error), vec![RuleIssueCode::InvalidShape]);
        assert_eq!(error.issues()[0].path, "which");
        let error = parse(&json!({
            "kind": "field",
            "field": "date",
            "op": "today",
            "which": "now"
        }))
        .expect_err("unknown basis");
        assert_eq!(codes(&error), vec![RuleIssueCode::InvalidShape]);
    }

    #[test]
    fn shape_errors_are_typed_and_pathed() {
        let cases: [(Value, &str); 7] = [
            (json!({"kind": "xor"}), "kind"),
            (
                json!({"kind": "field", "op": "equals", "value": "x"}),
                "field",
            ),
            (
                json!({"kind": "field", "field": "subject", "op": "nope", "value": "x"}),
                "op",
            ),
            (json!({"kind": "and"}), "children"),
            (json!({"kind": "and", "children": {}}), "children"),
            (json!({"kind": "not"}), "child"),
            (json!({"kind": "semantic", "expr": 5}), "expr"),
        ];
        for (input, expected_path) in cases {
            let error = parse(&input).expect_err("shape rejected");
            assert_eq!(codes(&error), vec![RuleIssueCode::InvalidShape], "{input}");
            assert_eq!(error.issues()[0].path, expected_path, "{input}");
        }
        let error = parse(&json!(5)).expect_err("non object");
        assert_eq!(codes(&error), vec![RuleIssueCode::InvalidShape]);
        assert_eq!(error.issues()[0].path, "");
        let error = leaf("subject", "equals", Some(Value::Null));
        assert_eq!(
            codes(&parse(&error).expect_err("null value")),
            vec![RuleIssueCode::InvalidShape]
        );
        let error = leaf("subject", "equals", Some(json!(["a", 1])));
        assert_eq!(
            codes(&parse(&error).expect_err("mixed array")),
            vec![RuleIssueCode::InvalidShape]
        );
        let error = leaf("subject", "equals", Some(json!({"from": "a"})));
        assert_eq!(
            codes(&parse(&error).expect_err("partial range")),
            vec![RuleIssueCode::InvalidShape]
        );
    }

    #[test]
    fn semantic_expression_needs_two_non_blank_characters() {
        for expr in ["", " ", "a", "  a  "] {
            let error = parse(&json!({"kind": "semantic", "expr": expr})).expect_err("short expr");
            assert_eq!(
                codes(&error),
                vec![RuleIssueCode::EmptySemanticExpression],
                "{expr}"
            );
            assert_eq!(error.issues()[0].path, "expr");
        }
        parse(&json!({"kind": "semantic", "expr": "催办"})).expect("CJK expr");
        parse(&json!({"kind": "semantic", "expr": "ab"})).expect("latin expr");
    }

    #[test]
    fn version_field_is_required_on_documents_and_supported_versions_only() {
        let root = leaf("subject", "contains", Some(json!("x")));
        parse(&json!({"version": 1, "root": root})).expect("version 1");
        let error = parse(&json!({"version": 2, "root": root})).expect_err("version 2");
        assert_eq!(codes(&error), vec![RuleIssueCode::UnsupportedVersion]);
        assert_eq!(error.issues()[0].path, "version");
        let error = parse(&json!({"version": "1", "root": root})).expect_err("string version");
        assert_eq!(codes(&error), vec![RuleIssueCode::InvalidShape]);
        let error = parse(&json!({"version": 1})).expect_err("missing root");
        assert_eq!(codes(&error), vec![RuleIssueCode::InvalidShape]);
        assert_eq!(error.issues()[0].path, "root");
        let error = parse(&json!({"root": root})).expect_err("missing version");
        assert_eq!(codes(&error), vec![RuleIssueCode::InvalidShape]);
        assert_eq!(error.issues()[0].path, "version");
    }

    #[test]
    fn every_field_operator_pair_from_the_vocabulary_is_enforced() {
        for field in RuleField::ALL {
            for operator in RuleOperator::ALL {
                let node = leaf(
                    field.as_wire(),
                    operator.as_wire(),
                    value_for(operator.value_kind()),
                );
                let allowed = field.allowed_ops().contains(&operator);
                match parse(&node) {
                    Ok(_) => assert!(allowed, "{field}/{operator} accepted but not allowed"),
                    Err(error) => {
                        if allowed {
                            panic!("{field}/{operator} rejected: {error}");
                        }
                        assert_eq!(
                            codes(&error),
                            vec![RuleIssueCode::OperatorNotAllowed],
                            "{field}/{operator}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn all_issues_are_collected_with_their_paths() {
        let error = parse(&json!({
            "kind": "and",
            "children": [
                leaf("subject", "gt", Some(json!(1))),
                {"kind": "semantic", "expr": "a"},
                leaf("date", "before", Some(json!("nope")))
            ]
        }))
        .expect_err("invalid children");
        assert_eq!(
            codes(&error),
            vec![
                RuleIssueCode::OperatorNotAllowed,
                RuleIssueCode::EmptySemanticExpression,
                RuleIssueCode::ValueTypeMismatch
            ]
        );
        assert_eq!(
            error
                .issues()
                .iter()
                .map(|issue| issue.path.as_str())
                .collect::<Vec<_>>(),
            vec!["children.0.op", "children.1.expr", "children.2.value"]
        );
    }

    #[test]
    fn serialization_revalidates_typed_trees() {
        let invalid = RuleTree::new(RuleNode::Field(FieldLeaf {
            field: RuleField::Subject,
            op: RuleOperator::Gt,
            value: Some(RuleValue::Number(serde_json::Number::from(1))),
            which: None,
        }));
        let error = serialize_rule_tree(&invalid).expect_err("invalid typed tree");
        assert_eq!(codes(&error), vec![RuleIssueCode::OperatorNotAllowed]);

        let mut unsupported = RuleTree::new(RuleNode::Semantic(SemanticLeaf {
            expr: "催办".to_owned(),
        }));
        unsupported.version = 2;
        let error = serialize_rule_tree(&unsupported).expect_err("unsupported version");
        assert_eq!(codes(&error), vec![RuleIssueCode::UnsupportedVersion]);
    }

    #[test]
    fn validate_is_the_same_boundary_as_parse() {
        let input = leaf("subject", "contains", Some(json!("x")));
        assert_eq!(
            validate_rule_tree(&input).expect("valid"),
            parse(&input).expect("valid")
        );
        assert_eq!(
            codes(&validate_rule_tree(&json!({"kind": "and", "children": []})).expect_err("bad")),
            vec![RuleIssueCode::EmptyGroup]
        );
    }

    #[test]
    fn json_text_syntax_errors_are_typed() {
        let error = parse_rule_tree_json("{not json").expect_err("syntax error");
        assert_eq!(codes(&error), vec![RuleIssueCode::InvalidShape]);
        assert_eq!(error.issues()[0].path, "");
        let tree = parse_rule_tree_json(r#"{"kind":"field","field":"subject","op":"exists"}"#)
            .expect("text parses");
        assert_eq!(tree.depth(), 0);
    }

    #[test]
    fn storage_round_trip_keeps_the_envelope() {
        let bare = json!({
            "kind": "and",
            "children": [
                leaf("subject", "contains", Some(json!("x"))),
                {"kind": "semantic", "expr": "正文在催进度"}
            ]
        });
        let tree = parse(&bare).expect("wire tree");
        let stored = serialize_rule_tree(&tree).expect("storage serializes");
        assert!(stored.starts_with(r#"{"version":1,"root":"#), "{stored}");
        assert_eq!(
            parse_rule_tree_json(&stored).expect("storage reloads"),
            tree
        );
        let via_serde: RuleTree = serde_json::from_str(&stored).expect("storage serde read path");
        assert_eq!(via_serde, tree);
        // storage and wire are different shapes by design
        assert_ne!(
            stored,
            serialize_wire_rule_tree(&tree).expect("wire serializes")
        );
    }

    #[test]
    fn wire_round_trip_is_the_bare_v1_1_node() {
        let bare = json!({
            "kind": "not",
            "child": {
                "kind": "field",
                "field": "date",
                "op": "between",
                "value": {"from": "2026-11-01", "to": "2026-11-30"},
                "which": "received"
            }
        });
        let tree = parse(&bare).expect("wire tree");
        let wire = serialize_wire_rule_tree(&tree).expect("wire serializes");
        let expected = r#"{"kind":"not","child":{"kind":"field","field":"date","op":"between","value":{"from":"2026-11-01","to":"2026-11-30"},"which":"received"}}"#;
        assert_eq!(wire, expected);
        assert_eq!(
            serde_json::to_string(&tree.to_wire()).expect("wire node"),
            wire
        );
        let reparsed = from_wire_json(&wire).expect("wire reparses");
        assert_eq!(reparsed, tree);
        assert_eq!(RuleTree::from_wire(tree.to_wire()), tree);
        assert_eq!(reparsed.version, RULE_AST_VERSION);
    }

    #[test]
    fn wire_input_accepts_a_versioned_envelope_but_output_is_bare() {
        let root = json!({"kind": "semantic", "expr": "催办"});
        let envelope = json!({"version": 1, "root": root});
        let tree = parse(&envelope).expect("envelope input");
        assert_eq!(tree.version, 1);
        let text = serde_json::to_string(&envelope).expect("envelope text");
        assert_eq!(from_wire_json(&text).expect("envelope text parses"), tree);
        let via_serde: RuleTree = serde_json::from_value(envelope).expect("lenient serde");
        assert_eq!(via_serde, tree);
        assert_eq!(
            serialize_wire_rule_tree(&tree).expect("wire"),
            r#"{"kind":"semantic","expr":"催办"}"#
        );
    }

    #[test]
    fn last_n_days_is_an_integer_in_the_c3_range() {
        for count in [1, 3650] {
            parse(&leaf("date", "last_n_days", Some(json!(count))))
                .expect("in-range count is valid");
        }
        for count in [0, 3651, 1_000_000, -1] {
            let error = parse(&leaf("date", "last_n_days", Some(json!(count))))
                .expect_err("out-of-range count");
            assert_eq!(
                codes(&error),
                vec![RuleIssueCode::ValueTypeMismatch],
                "{count}"
            );
            assert_eq!(error.issues()[0].path, "value");
        }
        let error =
            parse(&leaf("date", "last_n_days", Some(json!(3.5)))).expect_err("fractional count");
        assert_eq!(codes(&error), vec![RuleIssueCode::ValueTypeMismatch]);
        assert_eq!(
            error.issues()[0].message,
            "操作符 last_n_days 需要 1..=3650 的整数"
        );
    }
}
