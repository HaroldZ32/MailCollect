//! Rules page — category manager and the AND/OR/NOT condition-tree editor
//! (AC-M1-13).
//!
//! Two sections behind one tab rail:
//!
//! * 分类 — the persisted categories plus the computed 「未分类」 bucket the API
//!   deliberately does not return (`§7.1`). Create / rename / flag edits go
//!   through `POST|PATCH /api/categories`; a delete first asks without
//!   `confirm`, so a 409 carrying the cascade counts becomes an explicit
//!   confirmation bar instead of a silent failure.
//! * 规则 — every rule in display order (the two seed rules included), with
//!   enable toggles, delete, up/down reordering through
//!   `POST /api/rules/reorder`, and one draft editor for create/edit.
//!
//! The editor keeps a [`DraftNode`] mirror of the wire tree: every value stays
//! the raw text the user typed, and [`DraftNode::to_node`] is the single place
//! that parses it into the frozen [`RuleNode`] shape. The AND/OR/NOT depth is
//! checked against [`RULE_MAX_DEPTH`] after every structural edit, so the page
//! cannot submit a tree the AST boundary would reject. Field pickers offer only
//! the operators the field allows (`date` therefore offers the C3 date
//! operators `on` / `on_or_after` / `on_or_before` / `today` / `last_n_days` /
//! `this_week` / `next_week` / `this_month`).
//!
//! Saving compares the tree the server stored (its response row) with the tree
//! that was submitted — a genuine save/read-back equality check — before the
//! list is reloaded from `GET /api/rules`.

#![allow(dead_code)] // staged DI: the shell integration lane consumes this page from app.rs.

use std::fmt;

use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, space, text, text_input,
};
use iced::{Element, Length, Padding, Task};
use mc_shared::api::{
    CategoryListResponse, CreateCategoryInput, CreateRuleInput, ReorderRulesInput,
    RuleListResponse, UpdateCategoryInput, UpdateRuleInput,
};
use mc_shared::domain::{Category, Rule};
use mc_shared::rules::{
    AndNode, DateBasis, DateRange, FieldLeaf, NotNode, OrNode, RULE_LAST_N_DAYS_MAX,
    RULE_LAST_N_DAYS_MIN, RULE_MAX_DEPTH, RuleField, RuleNode, RuleOperator, RuleValue,
    RuleValueKind, SemanticLeaf,
};
use mc_shared::task_rules::{CategoryDeletionPreview, TaskDateField, TaskRule, TaskRuleList};
use serde::Deserialize;

mod task_dates;

use crate::net::{ApiClient, path_segment};
use crate::theme::{self, Severity};

/// The computed 「未分类」 bucket (`§7.1`); never a stored category.
pub const UNCATEGORIZED_NAME: &str = "未分类";

/* --------------------------------- sections --------------------------------- */

/// The two sections of the rules page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    /// Categories and their extraction flags.
    Categories,
    /// Rules and the condition-tree editor.
    Rules,
    /// Rules evaluated against extracted task dates.
    TaskDates,
}

impl Section {
    /// Every section, in tab order.
    pub const ALL: [Self; 3] = [Self::Categories, Self::Rules, Self::TaskDates];

    /// The CJK tab title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Categories => "分类",
            Self::Rules => "规则",
            Self::TaskDates => "任务日期规则",
        }
    }

    /// The one-character glyph used in the tab rail.
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Categories => "类",
            Self::Rules => "规",
            Self::TaskDates => "期",
        }
    }

    /// One-line description under the section heading.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::Categories => "分类决定邮件进入抽取还是只做群发提醒；「未分类」是计算态。",
            Self::Rules => "条件树支持 AND / OR / NOT，逻辑嵌套最多 8 层；种子规则可编辑、可删除。",
            Self::TaskDates => "依据已解析的任务日期添加分类标签。",
        }
    }
}

/* ---------------------------------- notices --------------------------------- */

/// A user-facing outcome line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Neutral information.
    Info(String),
    /// A write landed.
    Success(String),
    /// The write landed but something needs attention.
    Warning(String),
    /// A write, validation or probe failed.
    Error(String),
}

impl Notice {
    /// The badge severity for the line.
    #[must_use]
    pub const fn severity(&self) -> Severity {
        match self {
            Self::Info(_) => Severity::Info,
            Self::Success(_) => Severity::Success,
            Self::Warning(_) => Severity::Warning,
            Self::Error(_) => Severity::Danger,
        }
    }

    /// The line itself.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Info(text) | Self::Success(text) | Self::Warning(text) | Self::Error(text) => {
                text
            }
        }
    }
}

/* ------------------------------- picker labels ------------------------------ */

/// The CJK label of a rule field.
#[must_use]
pub const fn field_label(field: RuleField) -> &'static str {
    match field {
        RuleField::From => "发件人",
        RuleField::To => "收件人",
        RuleField::Cc => "抄送",
        RuleField::Subject => "主题",
        RuleField::Body => "正文",
        RuleField::Date => "日期",
        RuleField::ListId => "邮件列表 ID",
        RuleField::Precedence => "优先级头",
        RuleField::AutoSubmitted => "自动提交",
        RuleField::HasAttachments => "含附件",
        RuleField::AttachmentName => "附件名",
        RuleField::AttachmentMime => "附件类型",
        RuleField::AttachmentSize => "附件大小",
        RuleField::IsRead => "已读",
        RuleField::Folder => "文件夹",
        RuleField::Account => "账号",
        RuleField::ToCount => "收件人数",
        RuleField::CcCount => "抄送人数",
        RuleField::RecipientCount => "总收件人数",
        RuleField::IAmInTo => "我在收件人里",
        RuleField::FromIsNoReply => "发件人免回复",
    }
}

/// The CJK label of a rule operator (the eight date operators included).
#[must_use]
pub const fn operator_label(operator: RuleOperator) -> &'static str {
    match operator {
        RuleOperator::Equals => "等于",
        RuleOperator::NotEquals => "不等于",
        RuleOperator::Contains => "包含",
        RuleOperator::NotContains => "不包含",
        RuleOperator::WholeWord => "整词匹配",
        RuleOperator::StartsWith => "开头是",
        RuleOperator::EndsWith => "结尾是",
        RuleOperator::In => "属于列表",
        RuleOperator::Exists => "存在",
        RuleOperator::NotExists => "不存在",
        RuleOperator::Before => "早于",
        RuleOperator::After => "晚于",
        RuleOperator::Between => "介于",
        RuleOperator::Gt => "大于",
        RuleOperator::Lt => "小于",
        RuleOperator::Gte => "大于等于",
        RuleOperator::Lte => "小于等于",
        RuleOperator::IsTrue => "为真",
        RuleOperator::IsFalse => "为假",
        RuleOperator::On => "当天",
        RuleOperator::OnOrAfter => "当天或之后",
        RuleOperator::OnOrBefore => "当天或之前",
        RuleOperator::Today => "今天",
        RuleOperator::LastNDays => "最近 N 天",
        RuleOperator::ThisWeek => "本周",
        RuleOperator::NextWeek => "下周",
        RuleOperator::ThisMonth => "本月",
    }
}

/// The CJK label of a date basis.
#[must_use]
pub const fn date_basis_label(basis: DateBasis) -> &'static str {
    match basis {
        DateBasis::Sent => "发送时间",
        DateBasis::Received => "接收时间",
    }
}

/// A `pick_list` option for [`RuleField`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldChoice(pub RuleField);

impl fmt::Display for FieldChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(field_label(self.0))
    }
}

/// A `pick_list` option for [`RuleOperator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatorChoice(pub RuleOperator);

impl fmt::Display for OperatorChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(operator_label(self.0))
    }
}

/// A `pick_list` option for [`DateBasis`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateBasisChoice(pub DateBasis);

impl fmt::Display for DateBasisChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(date_basis_label(self.0))
    }
}

/// A `pick_list` option for a category; equality is by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryChoice {
    /// Category id.
    pub id: String,
    /// Category name.
    pub name: String,
}

impl fmt::Display for CategoryChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.name)
    }
}

/* --------------------------------- tree draft ------------------------------- */

/// One editable field leaf; every value is the raw text the user typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftField {
    /// Compared field.
    pub field: RuleField,
    /// Comparison operator.
    pub op: RuleOperator,
    /// Single string / number / date literal, or the comma list for `in`.
    pub value: String,
    /// `between` lower bound.
    pub range_from: String,
    /// `between` upper bound.
    pub range_to: String,
    /// Date basis, only meaningful for the `date` field.
    pub which: DateBasis,
}

/// The editor's mirror of a [`RuleNode`], with raw text values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftNode {
    /// A field leaf.
    Field(DraftField),
    /// A task date leaf with the shared date value editor.
    TaskDate(DraftField, TaskDateField),
    /// A semantic leaf.
    Semantic(String),
    /// An `AND` group.
    And(Vec<DraftNode>),
    /// An `OR` group.
    Or(Vec<DraftNode>),
    /// A `NOT` wrapper.
    Not(Box<DraftNode>),
}

impl DraftNode {
    /// A fresh leaf (`subject contains ""`) the user completes.
    #[must_use]
    pub fn default_field() -> Self {
        Self::Field(DraftField {
            field: RuleField::Subject,
            op: RuleOperator::Contains,
            value: String::new(),
            range_from: String::new(),
            range_to: String::new(),
            which: DateBasis::Sent,
        })
    }

    /// A fresh semantic leaf.
    #[must_use]
    pub fn default_semantic() -> Self {
        Self::Semantic(String::new())
    }

    /// Logic depth: AND/OR/NOT count 1, leaves 0.
    #[must_use]
    pub fn depth(&self) -> u8 {
        match self {
            Self::Field(_) | Self::TaskDate(..) | Self::Semantic(_) => 0,
            Self::Not(node) => node.depth().saturating_add(1),
            Self::And(children) | Self::Or(children) => children
                .iter()
                .map(Self::depth)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        }
    }

    /// Reads a stored wire node into the draft.
    #[must_use]
    pub fn from_node(node: &RuleNode) -> Self {
        match node {
            RuleNode::Field(leaf) => {
                let (value, range_from, range_to) = value_parts(leaf.value.as_ref());
                Self::Field(DraftField {
                    field: leaf.field,
                    op: leaf.op,
                    value,
                    range_from,
                    range_to,
                    which: leaf.which.unwrap_or(DateBasis::Sent),
                })
            }
            RuleNode::Semantic(leaf) => Self::Semantic(leaf.expr.clone()),
            RuleNode::And(group) => Self::And(group.children.iter().map(Self::from_node).collect()),
            RuleNode::Or(group) => Self::Or(group.children.iter().map(Self::from_node).collect()),
            RuleNode::Not(group) => Self::Not(Box::new(Self::from_node(&group.child))),
        }
    }

    /// Parses the draft into the frozen wire node, naming the first bad path.
    pub fn to_node(&self) -> Result<RuleNode, String> {
        self.convert("")
    }

    fn convert(&self, path: &str) -> Result<RuleNode, String> {
        match self {
            Self::Field(field) => field.to_leaf(path).map(RuleNode::Field),
            Self::TaskDate(..) => Err("邮件规则不支持任务日期条件".into()),
            Self::Semantic(expr) => {
                let expr = expr.trim();
                if expr.chars().count() < 2 {
                    return Err(format!("{path}：语义条件至少需要两个字符"));
                }
                Ok(RuleNode::Semantic(SemanticLeaf {
                    expr: expr.to_owned(),
                }))
            }
            Self::And(children) => {
                if children.is_empty() {
                    return Err(format!("{path}：AND 分组至少需要一个条件"));
                }
                let children = children
                    .iter()
                    .enumerate()
                    .map(|(index, child)| child.convert(&child_path(path, index)))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(RuleNode::And(AndNode { children }))
            }
            Self::Or(children) => {
                if children.is_empty() {
                    return Err(format!("{path}：OR 分组至少需要一个条件"));
                }
                let children = children
                    .iter()
                    .enumerate()
                    .map(|(index, child)| child.convert(&child_path(path, index)))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(RuleNode::Or(OrNode { children }))
            }
            Self::Not(child) => Ok(RuleNode::Not(NotNode {
                child: Box::new(child.convert(&format!("{path}/not"))?),
            })),
        }
    }

    /// One-line summary for the rule list.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::TaskDate(draft, field) => task_dates::summary(draft, *field),
            Self::Field(field) => {
                let value = field.value.trim();
                if value.is_empty() {
                    format!("{} {}", field_label(field.field), operator_label(field.op))
                } else {
                    format!(
                        "{} {} {}",
                        field_label(field.field),
                        operator_label(field.op),
                        value
                    )
                }
            }
            Self::Semantic(expr) => {
                if expr.trim().is_empty() {
                    "语义条件".to_owned()
                } else {
                    format!("“{}”", expr.trim())
                }
            }
            Self::And(children) => format!(
                "({})",
                children
                    .iter()
                    .map(Self::summary)
                    .collect::<Vec<_>>()
                    .join(" 且 ")
            ),
            Self::Or(children) => format!(
                "({})",
                children
                    .iter()
                    .map(Self::summary)
                    .collect::<Vec<_>>()
                    .join(" 或 ")
            ),
            Self::Not(child) => format!("非 ({})", child.summary()),
        }
    }
}

impl DraftField {
    fn to_leaf(&self, path: &str) -> Result<FieldLeaf, String> {
        if !self.field.allowed_ops().contains(&self.op) {
            return Err(format!("{path}：该字段不支持这个操作符"));
        }
        let value = match self.op.value_kind() {
            RuleValueKind::None => None,
            RuleValueKind::String => {
                let raw = self.value.trim();
                if raw.is_empty() {
                    return Err(format!("{path}：请填写匹配内容"));
                }
                Some(RuleValue::String(raw.to_owned()))
            }
            RuleValueKind::Number => {
                let number =
                    parse_number(&self.value).ok_or_else(|| format!("{path}：请填写数字"))?;
                if self.op == RuleOperator::LastNDays {
                    let raw = self.value.trim().parse::<u64>().map_err(|_| {
                        format!(
                            "{path}：最近 N 天必须是 {RULE_LAST_N_DAYS_MIN}–{RULE_LAST_N_DAYS_MAX} 的整数"
                        )
                    })?;
                    if !(RULE_LAST_N_DAYS_MIN..=RULE_LAST_N_DAYS_MAX).contains(&raw) {
                        return Err(format!(
                            "{path}：最近 N 天必须是 {RULE_LAST_N_DAYS_MIN}–{RULE_LAST_N_DAYS_MAX}"
                        ));
                    }
                }
                Some(RuleValue::Number(number))
            }
            RuleValueKind::Date => {
                let raw = self.value.trim();
                if raw.is_empty() {
                    return Err(format!("{path}：请填写日期（YYYY-MM-DD 或 RFC3339）"));
                }
                Some(RuleValue::String(raw.to_owned()))
            }
            RuleValueKind::StringList => {
                let items = split_list(&self.value);
                if items.is_empty() {
                    return Err(format!("{path}：请填写至少一个值"));
                }
                Some(RuleValue::StringList(items))
            }
            RuleValueKind::DateRange => {
                let from = self.range_from.trim();
                let to = self.range_to.trim();
                if from.is_empty() || to.is_empty() {
                    return Err(format!("{path}：请填写区间的起止日期"));
                }
                Some(RuleValue::DateRange(DateRange {
                    from: from.to_owned(),
                    to: to.to_owned(),
                }))
            }
        };
        let which = (self.field == RuleField::Date).then_some(self.which);
        Ok(FieldLeaf {
            field: self.field,
            op: self.op,
            value,
            which,
        })
    }
}

/// Extracts the raw text of a stored value for the draft.
fn value_parts(value: Option<&RuleValue>) -> (String, String, String) {
    match value {
        None => (String::new(), String::new(), String::new()),
        Some(RuleValue::String(text)) => (text.clone(), String::new(), String::new()),
        Some(RuleValue::Number(number)) => (number.to_string(), String::new(), String::new()),
        Some(RuleValue::Bool(value)) => (value.to_string(), String::new(), String::new()),
        Some(RuleValue::StringList(items)) => (items.join(", "), String::new(), String::new()),
        Some(RuleValue::DateRange(range)) => (String::new(), range.from.clone(), range.to.clone()),
    }
}

/// A path fragment for one child (`children.0`, `children.0/not`, …).
fn child_path(path: &str, index: usize) -> String {
    if path.is_empty() {
        format!("children.{index}")
    } else {
        format!("{path}/children.{index}")
    }
}

/// Parses a numeric literal, keeping integers as integers.
fn parse_number(raw: &str) -> Option<serde_json::Number> {
    let text = raw.trim();
    if let Ok(value) = text.parse::<i64>() {
        return Some(serde_json::Number::from(value));
    }
    let value = text.parse::<f64>().ok().filter(|value| value.is_finite())?;
    serde_json::Number::from_f64(value)
}

/// Splits a comma-separated list (ASCII or CJK comma), dropping blanks.
fn split_list(raw: &str) -> Vec<String> {
    raw.split([',', '，'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/* ---------------------------------- actions --------------------------------- */

/// One structural or value edit addressed by a node path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeAction {
    /// Wrap this node in a new AND group (it becomes the only child).
    WrapAnd,
    /// Wrap this node in a new OR group.
    WrapOr,
    /// Wrap this node in a NOT.
    WrapNot,
    /// Flip an AND group to OR or back.
    ToggleGroup,
    /// Append a field leaf (AND/OR groups only).
    AddField,
    /// Append a semantic leaf (AND/OR groups only).
    AddSemantic,
    /// Append an AND group holding one field leaf.
    AddGroup,
    /// Append a task leaf to a group.
    AddTaskField,
    /// Append a group containing a task leaf.
    AddTaskGroup,
    /// Select the stored task timestamp.
    TaskField(TaskDateField),
    /// Select the field (re-seeding the operator and value).
    Field(RuleField),
    /// Select the operator (re-seeding the value).
    Operator(RuleOperator),
    /// Change the single raw value.
    Value(String),
    /// Change the `between` lower bound.
    RangeFrom(String),
    /// Change the `between` upper bound.
    RangeTo(String),
    /// Change the `date` basis.
    Which(DateBasis),
    /// Change the semantic expression.
    SemanticExpr(String),
    /// Remove this node from its AND/OR parent (group children only).
    Remove,
}

/// Applies `action` at `path`; the caller enforces the depth ceiling.
pub fn apply_action(
    root: &mut DraftNode,
    path: &[usize],
    action: &NodeAction,
) -> Result<(), &'static str> {
    let node = node_mut(root, path).ok_or("找不到要编辑的条件")?;
    match action {
        NodeAction::WrapAnd => wrap(node, |inner| DraftNode::And(vec![inner])),
        NodeAction::WrapOr => wrap(node, |inner| DraftNode::Or(vec![inner])),
        NodeAction::WrapNot => wrap(node, |inner| DraftNode::Not(Box::new(inner))),
        NodeAction::ToggleGroup => match node {
            DraftNode::And(children) => {
                *node = DraftNode::Or(std::mem::take(children));
            }
            DraftNode::Or(children) => {
                *node = DraftNode::And(std::mem::take(children));
            }
            _ => return Err("只有 AND / OR 分组可以切换"),
        },
        NodeAction::AddField => push_child(node, DraftNode::default_field())?,
        NodeAction::AddSemantic => push_child(node, DraftNode::default_semantic())?,
        NodeAction::AddGroup => push_child(node, DraftNode::And(vec![DraftNode::default_field()]))?,
        NodeAction::AddTaskField => push_child(node, task_dates::blank())?,
        NodeAction::AddTaskGroup => push_child(node, DraftNode::And(vec![task_dates::blank()]))?,
        NodeAction::TaskField(field) => match node {
            DraftNode::TaskDate(_, selected) => *selected = *field,
            _ => return Err("只有任务日期条件可以选择此字段"),
        },
        NodeAction::Field(field) => match node {
            DraftNode::Field(draft) => draft.select_field(*field),
            _ => return Err("只有字段条件可以选择字段"),
        },
        NodeAction::Operator(operator) => match node {
            DraftNode::Field(draft) | DraftNode::TaskDate(draft, _) => {
                draft.select_operator(*operator)
            }
            _ => return Err("只有字段条件可以选择操作符"),
        },
        NodeAction::Value(value) => match node {
            DraftNode::Field(draft) | DraftNode::TaskDate(draft, _) => {
                draft.value.clone_from(value)
            }
            _ => return Err("只有字段条件可以填写值"),
        },
        NodeAction::RangeFrom(value) => match node {
            DraftNode::Field(draft) | DraftNode::TaskDate(draft, _) => {
                draft.range_from.clone_from(value)
            }
            _ => return Err("只有字段条件可以填写区间"),
        },
        NodeAction::RangeTo(value) => match node {
            DraftNode::Field(draft) | DraftNode::TaskDate(draft, _) => {
                draft.range_to.clone_from(value)
            }
            _ => return Err("只有字段条件可以填写区间"),
        },
        NodeAction::Which(basis) => match node {
            DraftNode::Field(draft) => draft.which = *basis,
            _ => return Err("只有日期条件可以选择判定基准"),
        },
        NodeAction::SemanticExpr(expr) => match node {
            DraftNode::Semantic(draft) => draft.clone_from(expr),
            _ => return Err("只有语义条件可以填写表达式"),
        },
        // Removal needs the parent, so it is handled by `remove_node`.
        NodeAction::Remove => return Err("请用删除按钮移除条件"),
    }
    Ok(())
}

/// Removes the node at `path` from its AND/OR parent.
pub fn remove_node(root: &mut DraftNode, path: &[usize]) -> Result<(), &'static str> {
    let Some((&index, parent_path)) = path.split_last() else {
        return Err("根条件不能删除");
    };
    let parent = node_mut(root, parent_path).ok_or("找不到要删除的条件")?;
    let children = match parent {
        DraftNode::And(children) | DraftNode::Or(children) => children,
        _ => return Err("请先删除 NOT 节点本身"),
    };
    if children.len() <= 1 {
        return Err("分组至少保留一个条件");
    }
    if index >= children.len() {
        return Err("找不到要删除的条件");
    }
    children.remove(index);
    Ok(())
}

/// Replaces `node` after building `wrap(previous)`.
fn wrap(node: &mut DraftNode, build: impl FnOnce(DraftNode) -> DraftNode) {
    let previous = std::mem::replace(node, DraftNode::default_semantic());
    *node = build(previous);
}

/// Appends a child to an AND/OR group.
fn push_child(node: &mut DraftNode, child: DraftNode) -> Result<(), &'static str> {
    match node {
        DraftNode::And(children) | DraftNode::Or(children) => {
            children.push(child);
            Ok(())
        }
        _ => Err("只有 AND / OR 分组可以添加条件"),
    }
}

/// Resolves `path` in the draft.
fn node_mut<'a>(node: &'a mut DraftNode, path: &[usize]) -> Option<&'a mut DraftNode> {
    match path.split_first() {
        None => Some(node),
        Some((&index, rest)) => match node {
            DraftNode::And(children) | DraftNode::Or(children) => children
                .get_mut(index)
                .and_then(|child| node_mut(child, rest)),
            DraftNode::Not(child) if index == 0 => node_mut(child, rest),
            _ => None,
        },
    }
}

impl DraftField {
    fn select_field(&mut self, field: RuleField) {
        let kind_changed = self.field.kind() != field.kind();
        self.field = field;
        if !field.allowed_ops().contains(&self.op) {
            self.op = field.allowed_ops()[0];
        }
        if kind_changed {
            self.reset_value();
        }
        if field != RuleField::Date {
            self.which = DateBasis::Sent;
        }
    }

    fn select_operator(&mut self, operator: RuleOperator) {
        let kind_changed = self.op.value_kind() != operator.value_kind();
        self.op = operator;
        if kind_changed {
            self.reset_value();
        }
    }

    fn reset_value(&mut self) {
        self.value = match self.op.value_kind() {
            RuleValueKind::Number => "1".to_owned(),
            _ => String::new(),
        };
        self.range_from.clear();
        self.range_to.clear();
    }
}

/* ----------------------------------- draft ---------------------------------- */

/// The rule editor's state.
#[derive(Debug, Clone)]
pub struct RuleDraft {
    /// Existing rule id, or `None` for a create.
    pub id: Option<String>,
    /// Rule name.
    pub name: String,
    /// Target category id.
    pub category_id: String,
    /// Whether the rule participates in classification.
    pub enabled: bool,
    /// The condition tree being edited.
    pub tree: DraftNode,
}

impl RuleDraft {
    /// A new rule draft targeting `category_id`.
    #[must_use]
    pub fn new(category_id: String) -> Self {
        Self {
            id: None,
            name: String::new(),
            category_id,
            enabled: true,
            tree: DraftNode::default_field(),
        }
    }

    /// The edit draft of a stored rule.
    #[must_use]
    pub fn from_rule(rule: &Rule) -> Self {
        Self {
            id: Some(rule.id.clone()),
            name: rule.name.clone(),
            category_id: rule.category_id.clone(),
            enabled: rule.enabled,
            tree: DraftNode::from_node(&rule.tree),
        }
    }

    /// Builds the `POST`/`PATCH` body; `None` is a create.
    fn to_create(&self) -> Result<CreateRuleInput, String> {
        if self.name.trim().is_empty() {
            return Err("请填写规则名称".to_owned());
        }
        if self.category_id.is_empty() {
            return Err("请选择目标分类".to_owned());
        }
        Ok(CreateRuleInput {
            name: self.name.trim().to_owned(),
            category_id: self.category_id.clone(),
            tree: self.tree.to_node()?,
            enabled: Some(self.enabled),
            order: None,
        })
    }
}

/* --------------------------------- messages --------------------------------- */

/// Everything the rules page reacts to.
#[derive(Debug, Clone)]
pub enum Message {
    /// Read categories and rules; the shell calls this on first mount.
    LoadAll,
    /// Re-read both lists.
    Retry,
    /// Switch sections.
    SectionSelected(Section),
    /// `GET /api/categories` settled.
    CategoriesLoaded(Result<Box<CategoryListResponse>, String>),
    /// `GET /api/rules` settled.
    RulesLoaded(Result<Box<RuleListResponse>, String>),
    /// Task rule list response.
    TaskRulesLoaded(Result<Box<TaskRuleList>, String>),
    /// Open an existing task rule.
    TaskRuleEditRequested(Box<TaskRule>),
    /// Task rule write response.
    TaskRuleSaved(Result<Box<TaskRule>, String>),
    /// Delete a task rule.
    TaskRuleDeleteRequested(String),
    /// Task rule deletion response.
    TaskRuleDeleted(Result<(), String>),
    /// Completed category preview.
    CategoryPreviewed(Result<Box<CategoryDeletionPreview>, String>),
    /* categories */
    /// New/edited category name.
    CategoryNameChanged(String),
    /// `enterTodo` flag of the category form.
    CategoryEnterTodo(bool),
    /// `broadcast` flag of the category form.
    CategoryBroadcast(bool),
    /// Save the category form (create or PATCH).
    CategorySubmitted,
    /// `POST|PATCH /api/categories` settled.
    CategorySaved(Result<Box<Category>, String>),
    /// Load one category into the form.
    CategoryEditRequested(Box<Category>),
    /// Leave the category edit form without writing.
    CategoryEditCancelled,
    /// Delete without `confirm` first.
    CategoryDeleteRequested(String),
    /// Delete again with `confirm=true` (cascade).
    CategoryDeleteConfirmed(String),
    /// `DELETE /api/categories/:id` settled.
    CategoryDeleted {
        /// The category id.
        id: String,
        /// The call outcome.
        result: Result<(), String>,
    },
    /* rules */
    /// Open a blank draft targeting the first category.
    RuleCreateRequested,
    /// Open the draft for one rule.
    RuleEditRequested(Box<Rule>),
    /// Close the draft without writing.
    RuleDraftClosed,
    /// Draft name changed.
    DraftNameChanged(String),
    /// Draft category changed.
    DraftCategorySelected(CategoryChoice),
    /// Draft enable flag changed.
    DraftEnabledToggled(bool),
    /// One node edit addressed by its path.
    DraftNodeEdit {
        /// Path from the root: group child index or `0` under NOT.
        path: Vec<usize>,
        /// The edit itself.
        action: NodeAction,
    },
    /// Submit the draft.
    RuleSubmitted,
    /// `POST|PATCH /api/rules` settled.
    RuleSaved(Result<Box<Rule>, String>),
    /// Delete one rule.
    RuleDeleteRequested(String),
    /// `DELETE /api/rules/:id` settled.
    RuleDeleted {
        /// The rule id.
        id: String,
        /// The call outcome.
        result: Result<(), String>,
    },
    /// Flip one rule's enable flag.
    RuleToggleRequested {
        /// The rule id.
        id: String,
        /// The current state; the request flips it.
        enabled: bool,
    },
    /// `PATCH /api/rules/:id` settled for the toggle.
    RuleToggled(Result<Box<Rule>, String>),
    /// Move one rule up or down and persist the new order.
    RuleMoveRequested {
        /// The rule id.
        id: String,
        /// Whether to move toward the start of the list.
        up: bool,
    },
    /// `POST /api/rules/reorder` settled.
    RulesReordered(Result<Box<RuleListResponse>, String>),
}

/* ----------------------------------- page ----------------------------------- */

/// The rules page state.
pub struct RulesPage {
    client: Option<ApiClient>,
    section: Section,
    loaded: bool,
    busy: bool,
    notice: Option<Notice>,
    categories: Vec<Category>,
    rules: Vec<Rule>,
    task_rules: Vec<TaskRule>,
    category_preview: Option<CategoryDeletionPreview>,
    category_name: String,
    category_enter_todo: bool,
    category_broadcast: bool,
    editing_category: Option<String>,
    confirm_delete: Option<(String, String)>,
    draft: Option<RuleDraft>,
    pending_tree: Option<RuleNode>,
    pending_check: Option<(String, RuleNode)>,
}

impl RulesPage {
    /// A page for `client`; nothing is read until [`Self::load`] runs.
    #[must_use]
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            section: Section::Categories,
            loaded: false,
            busy: false,
            notice: None,
            categories: Vec::new(),
            rules: Vec::new(),
            task_rules: Vec::new(),
            category_preview: None,
            category_name: String::new(),
            category_enter_todo: true,
            category_broadcast: false,
            editing_category: None,
            confirm_delete: None,
            draft: None,
            pending_tree: None,
            pending_check: None,
        }
    }

    /// The section currently displayed.
    #[must_use]
    pub const fn section(&self) -> Section {
        self.section
    }

    /// The stored categories.
    #[must_use]
    pub fn categories(&self) -> &[Category] {
        &self.categories
    }

    /// The stored rules, in display order.
    #[must_use]
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// The open draft, if any.
    #[must_use]
    pub fn draft(&self) -> Option<&RuleDraft> {
        self.draft.as_ref()
    }

    /// The last outcome line, if any.
    #[must_use]
    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// Reads both lists; the shell calls this on first mount.
    ///
    /// Without a client the page marks the read as finished and surfaces the
    /// offline reason instead of spinning on 正在加载.
    pub fn load(&mut self) -> Task<Message> {
        match self.client.clone() {
            Some(client) => {
                self.loaded = false;
                Task::batch([
                    Task::perform(fetch_categories(client.clone()), Message::CategoriesLoaded),
                    Task::perform(fetch_rules(client.clone()), Message::RulesLoaded),
                    Task::perform(task_dates::fetch(client), Message::TaskRulesLoaded),
                ])
            }
            None => {
                self.loaded = true;
                self.notice = Some(Notice::Error(
                    "本地服务未连接，无法读取分类与规则。请先启动 mc-server。".to_owned(),
                ));
                Task::none()
            }
        }
    }

    /// The page reducer.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::LoadAll | Message::Retry => return self.load(),
            Message::SectionSelected(section) => {
                if (self.section == Section::TaskDates) != (section == Section::TaskDates) {
                    self.draft = None;
                    self.pending_tree = None;
                    self.notice = None;
                    self.category_preview = None;
                }
                self.section = section;
            }
            Message::TaskRulesLoaded(Ok(response)) => self.task_rules = response.items,
            Message::TaskRulesLoaded(Err(error)) => self.failed(error),
            Message::TaskRuleEditRequested(rule) => self.open_task_rule(*rule),
            Message::TaskRuleSaved(Ok(_)) => {
                self.draft = None;
                self.notice = Some(Notice::Success("任务日期规则已保存。".into()));
                return self.load();
            }
            Message::TaskRuleSaved(Err(error)) | Message::TaskRuleDeleted(Err(error)) => {
                self.failed(error)
            }
            Message::TaskRuleDeleteRequested(id) => {
                let Some(client) = self.begin() else {
                    return Task::none();
                };
                return Task::perform(task_dates::remove(client, id), Message::TaskRuleDeleted);
            }
            Message::TaskRuleDeleted(Ok(())) => return self.load(),
            Message::CategoryPreviewed(Ok(preview)) => {
                self.busy = false;
                self.category_preview = Some(*preview);
            }
            Message::CategoryPreviewed(Err(error)) => self.failed(error),
            Message::CategoriesLoaded(Ok(response)) => {
                self.loaded = true;
                self.busy = false;
                self.categories = response.items;
            }
            Message::CategoriesLoaded(Err(error)) => {
                self.loaded = true;
                self.failed(error);
            }
            Message::RulesLoaded(Ok(response)) => {
                self.loaded = true;
                self.busy = false;
                self.rules = response.items;
                self.check_read_back();
            }
            Message::RulesLoaded(Err(error)) => {
                self.loaded = true;
                self.failed(error);
            }
            Message::CategoryNameChanged(value) => self.category_name = value,
            Message::CategoryEnterTodo(value) => self.category_enter_todo = value,
            Message::CategoryBroadcast(value) => self.category_broadcast = value,
            Message::CategorySubmitted => return self.submit_category(),
            Message::CategorySaved(Ok(category)) => {
                self.busy = false;
                let category = *category;
                if let Some(row) = self
                    .categories
                    .iter_mut()
                    .find(|existing| existing.id == category.id)
                {
                    *row = category;
                } else {
                    self.categories.push(category);
                }
                self.reset_category_form();
                self.notice = Some(Notice::Success("分类已保存。".to_owned()));
            }
            Message::CategorySaved(Err(error)) => self.failed(error),
            Message::CategoryEditRequested(category) => {
                self.editing_category = Some(category.id.clone());
                self.category_name = category.name.clone();
                self.category_enter_todo = category.enter_todo;
                self.category_broadcast = category.broadcast;
                self.notice = None;
            }
            Message::CategoryEditCancelled => self.reset_category_form(),
            Message::CategoryDeleteRequested(id) => return self.preview_category(id),
            Message::CategoryDeleteConfirmed(id) => return self.delete_category(id),
            Message::CategoryDeleted { id, result } => match result {
                Ok(()) => {
                    self.categories.retain(|category| category.id != id);
                    self.rules.retain(|rule| rule.category_id != id);
                    self.task_rules.retain(|rule| rule.category_id != id);
                    self.category_preview = None;
                    self.confirm_delete = None;
                    if self
                        .draft
                        .as_ref()
                        .is_some_and(|draft| draft.category_id == id)
                    {
                        self.draft = None;
                    }
                    if self.editing_category.as_deref() == Some(id.as_str()) {
                        self.reset_category_form();
                    }
                    self.notice = Some(Notice::Success("分类及其规则已删除。".to_owned()));
                }
                Err(error) => {
                    self.notice = Some(Notice::Error(error.clone()));
                    self.confirm_delete = Some((id, error));
                    self.category_preview = None;
                }
            },
            Message::RuleCreateRequested => {
                let Some(category) = self.categories.first() else {
                    self.notice = Some(Notice::Error(
                        "请先创建一个分类，规则需要目标分类。".to_owned(),
                    ));
                    return Task::none();
                };
                let mut draft = RuleDraft::new(category.id.clone());
                if self.section == Section::TaskDates {
                    draft.tree = task_dates::blank();
                }
                self.draft = Some(draft);
                self.pending_tree = None;
                self.notice = None;
            }
            Message::RuleEditRequested(rule) => {
                let rule = *rule;
                self.draft = Some(RuleDraft::from_rule(&rule));
                self.pending_tree = None;
                self.notice = None;
            }
            Message::RuleDraftClosed => {
                self.draft = None;
                self.pending_tree = None;
            }
            Message::DraftNameChanged(value) => {
                if let Some(draft) = self.draft.as_mut() {
                    draft.name = value;
                }
            }
            Message::DraftCategorySelected(choice) => {
                if let Some(draft) = self.draft.as_mut() {
                    draft.category_id = choice.id;
                }
            }
            Message::DraftEnabledToggled(value) => {
                if let Some(draft) = self.draft.as_mut() {
                    draft.enabled = value;
                }
            }
            Message::DraftNodeEdit { path, action } => {
                return self.edit_node(&path, &action);
            }
            Message::RuleSubmitted => return self.submit_rule(),
            Message::RuleSaved(Ok(rule)) => {
                self.busy = false;
                let rule = *rule;
                self.pending_check = self.pending_tree.take().map(|sent| (rule.id.clone(), sent));
                self.notice = Some(Notice::Success("规则已保存，正在回读校验。".to_owned()));
                self.draft = None;
                self.upsert_rule(rule);
                return self.reload_rules();
            }
            Message::RuleSaved(Err(error)) => self.failed(error),
            Message::RuleDeleteRequested(id) => return self.delete_rule(id),
            Message::RuleDeleted { id, result } => match result {
                Ok(()) => {
                    self.rules.retain(|rule| rule.id != id);
                    if self
                        .draft
                        .as_ref()
                        .is_some_and(|draft| draft.id.as_deref() == Some(id.as_str()))
                    {
                        self.draft = None;
                    }
                    self.notice = Some(Notice::Success("规则已删除。".to_owned()));
                }
                Err(error) => self.notice = Some(Notice::Error(error)),
            },
            Message::RuleToggleRequested { id, enabled } => {
                return self.toggle_rule(id, !enabled);
            }
            Message::RuleToggled(Ok(rule)) => {
                self.busy = false;
                self.upsert_rule(*rule);
                self.notice = Some(Notice::Success("规则状态已更新。".to_owned()));
            }
            Message::RuleToggled(Err(error)) => self.failed(error),
            Message::RuleMoveRequested { id, up } => return self.move_rule(&id, up),
            Message::RulesReordered(Ok(response)) => {
                self.busy = false;
                self.rules = response.items;
                self.notice = Some(Notice::Success("规则顺序已保存。".to_owned()));
            }
            Message::RulesReordered(Err(error)) => {
                self.failed(error);
                return self.reload_rules();
            }
        }

        Task::none()
    }

    fn failed(&mut self, error: String) {
        self.busy = false;
        self.notice = Some(Notice::Error(error));
    }

    fn reset_category_form(&mut self) {
        self.category_name.clear();
        self.category_enter_todo = true;
        self.category_broadcast = false;
        self.editing_category = None;
        self.confirm_delete = None;
        self.category_preview = None;
    }

    fn upsert_rule(&mut self, rule: Rule) {
        if let Some(row) = self.rules.iter_mut().find(|row| row.id == rule.id) {
            *row = rule;
        } else {
            self.rules.push(rule);
        }
        self.rules
            .sort_by_key(|rule| (rule.order, rule.name.clone()));
    }

    /// Marks the page busy and hands back a client, or surfaces "offline".
    fn begin(&mut self) -> Option<ApiClient> {
        match self.client.clone() {
            Some(client) => {
                self.busy = true;
                self.notice = None;
                Some(client)
            }
            None => {
                self.busy = false;
                self.notice = Some(Notice::Error(
                    "本地服务未连接，无法保存。请先启动 mc-server。".to_owned(),
                ));
                None
            }
        }
    }

    fn submit_category(&mut self) -> Task<Message> {
        let name = self.category_name.trim().to_owned();
        if name.is_empty() {
            self.notice = Some(Notice::Error("请填写分类名称。".to_owned()));
            return Task::none();
        }
        if name == UNCATEGORIZED_NAME {
            self.notice = Some(Notice::Error(
                "「未分类」是计算态，不能作为分类名称。".to_owned(),
            ));
            return Task::none();
        }
        let editing = self.editing_category.clone();
        let enter_todo = self.category_enter_todo;
        let broadcast = self.category_broadcast;
        let Some(client) = self.begin() else {
            return Task::none();
        };
        match editing {
            Some(id) => {
                let input = UpdateCategoryInput {
                    name: Some(name),
                    enter_todo: Some(enter_todo),
                    broadcast: Some(broadcast),
                };
                Task::perform(update_category(client, id, input), Message::CategorySaved)
            }
            None => {
                let input = CreateCategoryInput {
                    name,
                    enter_todo,
                    broadcast,
                };
                Task::perform(create_category(client, input), Message::CategorySaved)
            }
        }
    }

    fn preview_category(&mut self, id: String) -> Task<Message> {
        self.category_preview = None;
        self.confirm_delete = None;
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(
            async move {
                client
                    .get_json::<CategoryDeletionPreview>(&format!(
                        "/api/categories/{}/deletion",
                        path_segment(&id)
                    ))
                    .await
                    .map(Box::new)
                    .map_err(|error| error.to_string())
            },
            Message::CategoryPreviewed,
        )
    }

    fn delete_category(&mut self, id: String) -> Task<Message> {
        let Some(preview) = self
            .category_preview
            .take()
            .filter(|preview| preview.category_id == id)
        else {
            return self.preview_category(id);
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(
            delete_category(client, id.clone(), preview.revision),
            move |result| Message::CategoryDeleted { id, result },
        )
    }

    fn edit_node(&mut self, path: &[usize], action: &NodeAction) -> Task<Message> {
        let outcome = {
            let Some(draft) = self.draft.as_mut() else {
                return Task::none();
            };
            let mut next = draft.tree.clone();
            match match action {
                NodeAction::Remove => remove_node(&mut next, path),
                _ => apply_action(&mut next, path, action),
            } {
                Ok(()) if next.depth() > RULE_MAX_DEPTH => {
                    Err(format!("逻辑嵌套最多 {RULE_MAX_DEPTH} 层，不能再加深。"))
                }
                Ok(()) => {
                    draft.tree = next;
                    Ok(())
                }
                Err(reason) => Err(reason.to_owned()),
            }
        };
        self.notice = match outcome {
            Ok(()) => None,
            Err(reason) => Some(Notice::Error(reason)),
        };
        Task::none()
    }

    fn submit_rule(&mut self) -> Task<Message> {
        let Some(draft) = self.draft.clone() else {
            return Task::none();
        };
        if self.section == Section::TaskDates {
            return self.submit_task_rule(draft);
        }
        let create = match draft.to_create() {
            Ok(create) => create,
            Err(reason) => {
                self.notice = Some(Notice::Error(reason));
                return Task::none();
            }
        };
        self.pending_tree = Some(create.tree.clone());
        let Some(client) = self.begin() else {
            return Task::none();
        };
        match draft.id {
            Some(id) => {
                let input = UpdateRuleInput {
                    name: Some(create.name),
                    category_id: Some(create.category_id),
                    tree: Some(create.tree),
                    enabled: create.enabled,
                    order: None,
                };
                Task::perform(update_rule(client, id, input), Message::RuleSaved)
            }
            None => Task::perform(create_rule(client, create), Message::RuleSaved),
        }
    }

    fn toggle_rule(&mut self, id: String, enabled: bool) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        let input = UpdateRuleInput {
            name: None,
            category_id: None,
            tree: None,
            enabled: Some(enabled),
            order: None,
        };
        Task::perform(update_rule(client, id, input), Message::RuleToggled)
    }

    fn delete_rule(&mut self, id: String) -> Task<Message> {
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(delete_rule(client, id.clone()), move |result| {
            Message::RuleDeleted { id, result }
        })
    }

    fn move_rule(&mut self, id: &str, up: bool) -> Task<Message> {
        let Some(index) = self.rules.iter().position(|rule| rule.id == id) else {
            return Task::none();
        };
        let target = if up {
            index.checked_sub(1)
        } else {
            (index + 1 < self.rules.len()).then_some(index + 1)
        };
        let Some(target) = target else {
            return Task::none();
        };
        self.rules.swap(index, target);
        let ids = self.rules.iter().map(|rule| rule.id.clone()).collect();
        let Some(client) = self.begin() else {
            return Task::none();
        };
        Task::perform(
            reorder_rules(client, ReorderRulesInput { ids }),
            Message::RulesReordered,
        )
    }

    /// Compares the freshly read list with what was submitted, so "saved" is
    /// only reported as success when the server's own read-back agrees.
    fn check_read_back(&mut self) {
        let Some((id, sent)) = self.pending_check.take() else {
            return;
        };
        match self.rules.iter().find(|rule| rule.id == id) {
            Some(rule) if rule.tree == sent => {
                self.notice = Some(Notice::Success(
                    "规则已保存，服务端回读的条件树一致。".to_owned(),
                ));
            }
            Some(_) => {
                self.notice = Some(Notice::Warning(
                    "规则已保存，但服务端回读的条件树与提交不一致，请检查。".to_owned(),
                ));
            }
            None => {
                self.notice = Some(Notice::Warning(
                    "规则已保存，但回读列表里没有这条规则，请刷新。".to_owned(),
                ));
            }
        }
    }

    fn reload_rules(&self) -> Task<Message> {
        match self.client.clone() {
            Some(client) => Task::perform(fetch_rules(client), Message::RulesLoaded),
            None => Task::none(),
        }
    }

    /* ----------------------------------- view ---------------------------------- */

    /// Renders the page.
    #[must_use]
    pub fn view(&self) -> Element<'_, Message> {
        let header = column![
            text("规则与分类").size(20).color(theme::tokens().text),
            text("分类决定去向，规则用条件树挑选邮件；保存后会从服务端回读校验。")
                .size(12)
                .color(theme::tokens().text_muted),
        ]
        .spacing(4);

        let body = if !self.loaded {
            column![
                text("正在读取分类与规则…")
                    .size(13)
                    .color(theme::tokens().text_muted),
                ghost("重试", Some(Message::Retry)),
            ]
            .spacing(8)
        } else {
            let content = match self.section {
                Section::Categories => self.categories_section(),
                Section::Rules => self.rules_section(),
                Section::TaskDates => self.task_editor(),
            };
            column![self.notice_line(), content].spacing(10)
        };

        container(
            column![
                header,
                row![self.tab_rail(), scrollable(body).height(Length::Fill)]
                    .spacing(16)
                    .height(Length::Fill)
            ]
            .spacing(14),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(24)
        .style(theme::card_style)
        .into()
    }

    fn tab_rail(&self) -> Element<'_, Message> {
        let mut rail = column![].spacing(4).width(Length::Fixed(150.0));
        for section in Section::ALL {
            let active = section == self.section;
            rail = rail.push(
                button(text(format!("{}   {}", section.glyph(), section.title())).size(13))
                    .width(Length::Fill)
                    .padding([9, 12])
                    .on_press(Message::SectionSelected(section))
                    .style(move |theme, status| theme::nav_item_style(active, theme, status)),
            );
        }
        rail.into()
    }

    fn notice_line(&self) -> Element<'_, Message> {
        match &self.notice {
            Some(notice) => container(text(notice.text()).size(12))
                .width(Length::Fill)
                .padding([8, 12])
                .style(move |theme| theme::badge_style(notice.severity(), theme))
                .into(),
            None => container(text("")).height(Length::Fixed(0.0)).into(),
        }
    }

    fn categories_section(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(8).width(Length::Fill);
        list = list.push(self.uncategorized_row());
        for category in &self.categories {
            list = list.push(self.category_row(category));
        }

        let confirm: Element<'_, Message> = match &self.category_preview {
            Some(preview) => column![
                text(format!(
                    "邮件规则 {}，邮件标签 {}，任务规则 {}，任务标签 {}",
                    preview.mail_rule_count,
                    preview.mail_label_count,
                    preview.task_rule_count,
                    preview.task_label_count
                ))
                .size(12)
                .color(theme::tokens().warning),
                row![
                    ghost(
                        "确认删除分类及其规则",
                        Some(Message::CategoryDeleteConfirmed(
                            preview.category_id.clone()
                        ))
                    ),
                    ghost("取消", Some(Message::CategoryEditCancelled)),
                ]
                .spacing(8),
            ]
            .spacing(6)
            .into(),
            None => match &self.confirm_delete {
                Some((id, _)) => ghost(
                    "重新预览删除",
                    Some(Message::CategoryDeleteRequested(id.clone())),
                ),
                None => container(text("")).height(Length::Fixed(0.0)).into(),
            },
        };

        column![
            text(Section::Categories.hint())
                .size(12)
                .color(theme::tokens().text_muted),
            list,
            confirm,
            divider(),
            self.category_form(),
        ]
        .spacing(10)
        .into()
    }

    fn uncategorized_row(&self) -> Element<'_, Message> {
        container(
            row![
                text(UNCATEGORIZED_NAME)
                    .size(13)
                    .color(theme::tokens().text_muted),
                container(text("计算态").size(11))
                    .padding([3, 8])
                    .style(|theme| theme::badge_style(Severity::Info, theme)),
                text("不进入抽取，不能编辑或删除。")
                    .size(11)
                    .color(theme::tokens().text_faint),
            ]
            .spacing(8)
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding(12)
        .style(theme::sunken_style)
        .into()
    }

    fn category_row(&self, category: &Category) -> Element<'_, Message> {
        let mut flags = row![].spacing(6);
        if category.enter_todo && !category.broadcast {
            flags = flags.push(
                container(text("进入抽取").size(11))
                    .padding([3, 8])
                    .style(|theme| theme::badge_style(Severity::Success, theme)),
            );
        }
        if category.broadcast {
            flags = flags.push(
                container(text("仅群发提醒").size(11))
                    .padding([3, 8])
                    .style(|theme| theme::badge_style(Severity::Warning, theme)),
            );
        }
        if !category.enter_todo && !category.broadcast {
            flags = flags.push(
                container(text("不进入抽取").size(11))
                    .padding([3, 8])
                    .style(|theme| theme::badge_style(Severity::Info, theme)),
            );
        }

        container(
            row![
                column![
                    text(category.name.clone())
                        .size(13)
                        .color(theme::tokens().text),
                    flags,
                ]
                .spacing(4),
                space::horizontal(),
                ghost(
                    "编辑",
                    Some(Message::CategoryEditRequested(Box::new(category.clone())))
                ),
                ghost(
                    "删除",
                    Some(Message::CategoryDeleteRequested(category.id.clone()))
                ),
            ]
            .spacing(8)
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding(12)
        .style(theme::sunken_style)
        .into()
    }

    fn category_form(&self) -> Element<'_, Message> {
        let editing = self.editing_category.is_some();
        let title = if editing {
            "编辑分类"
        } else {
            "新建分类"
        };

        column![
            text(title).size(14).color(theme::tokens().text),
            field(
                "分类名称（必填）",
                text_input("例如 工作、账单", &self.category_name)
                    .padding([9, 12])
                    .width(Length::Fill)
                    .on_input(Message::CategoryNameChanged)
                    .into(),
            ),
            checkbox(self.category_enter_todo)
                .label("允许进入 LLM 抽取（enterTodo）")
                .text_size(12)
                .on_toggle(Message::CategoryEnterTodo),
            checkbox(self.category_broadcast)
                .label("只做群发提醒，不抽取（broadcast）")
                .text_size(12)
                .on_toggle(Message::CategoryBroadcast),
            row![
                primary(
                    if editing {
                        "保存分类"
                    } else {
                        "创建分类"
                    },
                    (!self.busy).then_some(Message::CategorySubmitted)
                ),
                ghost(
                    "取消编辑",
                    editing.then_some(Message::CategoryEditCancelled)
                ),
            ]
            .spacing(8),
        ]
        .spacing(10)
        .into()
    }

    fn rules_section(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(8).width(Length::Fill);
        if self.rules.is_empty() {
            list = list.push(
                text("还没有规则；首次引导后会生成两条种子规则。")
                    .size(12)
                    .color(theme::tokens().text_faint),
            );
        }
        for (index, rule) in self.rules.iter().enumerate() {
            list = list.push(self.rule_row(rule, index));
        }

        let editor: Element<'_, Message> = match &self.draft {
            Some(draft) => self.draft_editor(draft),
            None => column![row![primary(
                "新建规则",
                (!self.busy).then_some(Message::RuleCreateRequested)
            )]]
            .into(),
        };

        column![
            text(Section::Rules.hint())
                .size(12)
                .color(theme::tokens().text_muted),
            text("种子规则（点名给我 / 群发、通知）可编辑或删除，删除后不会重播。")
                .size(11)
                .color(theme::tokens().text_faint),
            list,
            divider(),
            editor,
        ]
        .spacing(10)
        .into()
    }

    fn rule_row(&self, rule: &Rule, index: usize) -> Element<'_, Message> {
        let category = self
            .categories
            .iter()
            .find(|category| category.id == rule.category_id)
            .map(|category| category.name.clone())
            .unwrap_or_else(|| UNCATEGORIZED_NAME.to_owned());
        let state = if rule.enabled {
            "启用中"
        } else {
            "已停用"
        };
        let severity = if rule.enabled {
            Severity::Success
        } else {
            Severity::Warning
        };
        let summary = DraftNode::from_node(&rule.tree).summary();
        let toggle_label = if rule.enabled { "停用" } else { "启用" };
        let up = index > 0;
        let down = index + 1 < self.rules.len();

        container(
            column![
                row![
                    text(rule.name.clone()).size(13).color(theme::tokens().text),
                    container(text(state).size(11))
                        .padding([3, 8])
                        .style(move |theme| theme::badge_style(severity, theme)),
                    text(format!("分类：{category} · 顺序 {}", rule.order))
                        .size(11)
                        .color(theme::tokens().text_faint),
                    space::horizontal(),
                    ghost(
                        "编辑",
                        Some(Message::RuleEditRequested(Box::new(rule.clone())))
                    ),
                    ghost("删除", Some(Message::RuleDeleteRequested(rule.id.clone()))),
                ]
                .spacing(8)
                .align_y(iced::Center),
                text(summary).size(11).color(theme::tokens().text_muted),
                row![
                    ghost(
                        toggle_label,
                        Some(Message::RuleToggleRequested {
                            id: rule.id.clone(),
                            enabled: rule.enabled,
                        })
                    ),
                    ghost(
                        "上移",
                        up.then(|| Message::RuleMoveRequested {
                            id: rule.id.clone(),
                            up: true,
                        })
                    ),
                    ghost(
                        "下移",
                        down.then(|| Message::RuleMoveRequested {
                            id: rule.id.clone(),
                            up: false,
                        })
                    ),
                ]
                .spacing(6),
            ]
            .spacing(6),
        )
        .width(Length::Fill)
        .padding(12)
        .style(theme::sunken_style)
        .into()
    }

    fn draft_editor<'a>(&'a self, draft: &'a RuleDraft) -> Element<'a, Message> {
        let title = if draft.id.is_some() {
            "编辑规则"
        } else {
            "新建规则"
        };
        let choices: Vec<CategoryChoice> = self
            .categories
            .iter()
            .map(|category| CategoryChoice {
                id: category.id.clone(),
                name: category.name.clone(),
            })
            .collect();
        let selected = choices
            .iter()
            .find(|choice| choice.id == draft.category_id)
            .cloned();

        let mut form = column![].spacing(10).width(Length::Fill);
        form = form.push(text(title).size(14).color(theme::tokens().text));
        form = form.push(field(
            "规则名称（必填）",
            text_input("例如 点名给我的邮件", &draft.name)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(Message::DraftNameChanged)
                .into(),
        ));
        form = form.push(field(
            "目标分类",
            pick_list(choices, selected, Message::DraftCategorySelected)
                .padding([9, 12])
                .width(Length::Fill)
                .into(),
        ));
        form = form.push(
            checkbox(draft.enabled)
                .label("启用规则")
                .text_size(12)
                .on_toggle(Message::DraftEnabledToggled),
        );
        form = form.push(
            row![
                text(format!(
                    "逻辑嵌套深度 {}/{}",
                    draft.tree.depth(),
                    RULE_MAX_DEPTH
                ))
                .size(11)
                .color(if draft.tree.depth() >= RULE_MAX_DEPTH {
                    theme::tokens().warning
                } else {
                    theme::tokens().text_faint
                }),
                text("叶子条件不计层；AND / OR / NOT 每一层计 1。")
                    .size(11)
                    .color(theme::tokens().text_faint),
            ]
            .spacing(10),
        );
        form = form.push(self.node_view(&draft.tree, &[], true));
        form = form.push(
            row![
                primary("保存规则", (!self.busy).then_some(Message::RuleSubmitted)),
                ghost("取消", Some(Message::RuleDraftClosed)),
            ]
            .spacing(8),
        );
        form.into()
    }

    /// One recursive node card. `removable` is true for group children only.
    fn node_view<'a>(
        &'a self,
        node: &'a DraftNode,
        path: &[usize],
        removable: bool,
    ) -> Element<'a, Message> {
        let mut card = column![].spacing(8).width(Length::Fill);

        match node {
            DraftNode::Field(field) => {
                card = card.push(self.field_editor(field, path));
            }
            DraftNode::TaskDate(leaf, selected) => {
                card = card.push(self.task_date_editor(leaf, *selected, path));
            }
            DraftNode::Semantic(expr) => {
                card = card.push(text("语义条件").size(11).color(theme::tokens().text_faint));
                card = card.push(field(
                    "自然语言谓词（至少两个字符，由 LLM 判定）",
                    text_input("例如 正文在催进度", expr)
                        .padding([9, 12])
                        .width(Length::Fill)
                        .on_input(draft_input(path, NodeAction::SemanticExpr))
                        .into(),
                ));
            }
            DraftNode::And(children) | DraftNode::Or(children) => {
                let is_and = matches!(node, DraftNode::And(_));
                card = card.push(
                    row![
                        text(if is_and {
                            "AND 分组（全部满足）"
                        } else {
                            "OR 分组（任一满足）"
                        })
                        .size(12)
                        .color(theme::tokens().text),
                        space::horizontal(),
                        ghost(
                            "切换 AND / OR",
                            Some(node_message(path, NodeAction::ToggleGroup))
                        ),
                        ghost(
                            "添加条件",
                            Some(node_message(
                                path,
                                if self.section == Section::TaskDates {
                                    NodeAction::AddTaskField
                                } else {
                                    NodeAction::AddField
                                }
                            ))
                        ),
                        if self.section == Section::TaskDates {
                            space::horizontal().into()
                        } else {
                            ghost(
                                "添加语义",
                                Some(node_message(path, NodeAction::AddSemantic)),
                            )
                        },
                        ghost(
                            "添加分组",
                            Some(node_message(
                                path,
                                if self.section == Section::TaskDates {
                                    NodeAction::AddTaskGroup
                                } else {
                                    NodeAction::AddGroup
                                }
                            ))
                        ),
                    ]
                    .spacing(6)
                    .align_y(iced::Center),
                );
                for (index, child) in children.iter().enumerate() {
                    let mut child_path = path.to_vec();
                    child_path.push(index);
                    card = card.push(container(self.node_view(child, &child_path, true)).padding(
                        Padding {
                            top: 4.0,
                            right: 0.0,
                            bottom: 4.0,
                            left: 10.0,
                        },
                    ));
                }
            }
            DraftNode::Not(child) => {
                card = card.push(
                    text("NOT（取反）")
                        .size(12)
                        .color(theme::tokens().text_muted),
                );
                card = card.push(
                    container(self.node_view(child, &not_path(path), false)).padding(Padding {
                        top: 4.0,
                        right: 0.0,
                        bottom: 4.0,
                        left: 10.0,
                    }),
                );
            }
        }

        let mut actions = row![].spacing(6).align_y(iced::Center);
        if !matches!(
            node,
            DraftNode::Field(_) | DraftNode::TaskDate(..) | DraftNode::Semantic(_)
        ) {
            if matches!(node, DraftNode::Not(_)) {
                actions = actions.push(ghost(
                    "包为 AND",
                    Some(node_message(path, NodeAction::WrapAnd)),
                ));
                actions = actions.push(ghost(
                    "包为 OR",
                    Some(node_message(path, NodeAction::WrapOr)),
                ));
            }
        } else {
            actions = actions.push(ghost(
                "包为 AND",
                Some(node_message(path, NodeAction::WrapAnd)),
            ));
            actions = actions.push(ghost(
                "包为 OR",
                Some(node_message(path, NodeAction::WrapOr)),
            ));
        }
        if !matches!(node, DraftNode::Not(_)) {
            actions = actions.push(ghost(
                "包为 NOT",
                Some(node_message(path, NodeAction::WrapNot)),
            ));
        }
        if removable {
            actions = actions.push(ghost(
                "删除条件",
                Some(node_message(path, NodeAction::Remove)),
            ));
        }
        card = card.push(actions);

        container(card)
            .width(Length::Fill)
            .padding(10)
            .style(theme::sunken_style)
            .into()
    }

    fn field_editor<'a>(&'a self, leaf: &'a DraftField, path: &[usize]) -> Element<'a, Message> {
        let fields: Vec<FieldChoice> = RuleField::ALL.iter().copied().map(FieldChoice).collect();
        let operators: Vec<OperatorChoice> = leaf
            .field
            .allowed_ops()
            .iter()
            .copied()
            .map(OperatorChoice)
            .collect();

        let field_path = path.to_vec();
        let operator_path = path.to_vec();
        let mut column_editor = column![
            field(
                "字段",
                pick_list(
                    fields,
                    Some(FieldChoice(leaf.field)),
                    move |choice: FieldChoice| {
                        node_message(&field_path, NodeAction::Field(choice.0))
                    },
                )
                .padding([8, 10])
                .width(Length::Fill)
                .into(),
            ),
            field(
                "操作符",
                pick_list(
                    operators,
                    Some(OperatorChoice(leaf.op)),
                    move |choice: OperatorChoice| {
                        node_message(&operator_path, NodeAction::Operator(choice.0))
                    },
                )
                .padding([8, 10])
                .width(Length::Fill)
                .into(),
            ),
        ]
        .spacing(8)
        .width(Length::Fill);

        column_editor = column_editor.push(self.value_editor(leaf, path));

        if leaf.field == RuleField::Date {
            let which_path = path.to_vec();
            column_editor = column_editor.push(field(
                "日期基准",
                pick_list(
                    [
                        DateBasisChoice(DateBasis::Sent),
                        DateBasisChoice(DateBasis::Received),
                    ],
                    Some(DateBasisChoice(leaf.which)),
                    move |choice: DateBasisChoice| {
                        node_message(&which_path, NodeAction::Which(choice.0))
                    },
                )
                .padding([8, 10])
                .width(Length::Fill)
                .into(),
            ));
        }

        column_editor.into()
    }

    fn value_editor<'a>(&'a self, leaf: &'a DraftField, path: &[usize]) -> Element<'a, Message> {
        match leaf.op.value_kind() {
            RuleValueKind::None => text("该操作符不需要值。")
                .size(11)
                .color(theme::tokens().text_faint)
                .into(),
            RuleValueKind::String => field(
                "匹配内容（必填）",
                text_input("要匹配的文本", &leaf.value)
                    .padding([8, 10])
                    .width(Length::Fill)
                    .on_input(draft_input(path, NodeAction::Value))
                    .into(),
            ),
            RuleValueKind::Number => field(
                if leaf.op == RuleOperator::LastNDays {
                    "天数（1–3650，必填）"
                } else {
                    "数字（必填）"
                },
                text_input("例如 3", &leaf.value)
                    .padding([8, 10])
                    .width(Length::Fill)
                    .on_input(draft_input(path, NodeAction::Value))
                    .into(),
            ),
            RuleValueKind::Date => field(
                "日期（YYYY-MM-DD 或 RFC3339，必填）",
                text_input("2026-11-12", &leaf.value)
                    .padding([8, 10])
                    .width(Length::Fill)
                    .on_input(draft_input(path, NodeAction::Value))
                    .into(),
            ),
            RuleValueKind::StringList => field(
                "值列表（逗号分隔，必填）",
                text_input("a@example.com, b@example.com", &leaf.value)
                    .padding([8, 10])
                    .width(Length::Fill)
                    .on_input(draft_input(path, NodeAction::Value))
                    .into(),
            ),
            RuleValueKind::DateRange => column![
                field(
                    "区间起点（含）",
                    text_input("2026-11-01", &leaf.range_from)
                        .padding([8, 10])
                        .width(Length::Fill)
                        .on_input(draft_input(path, NodeAction::RangeFrom))
                        .into(),
                ),
                field(
                    "区间终点（含）",
                    text_input("2026-11-30", &leaf.range_to)
                        .padding([8, 10])
                        .width(Length::Fill)
                        .on_input(draft_input(path, NodeAction::RangeTo))
                        .into(),
                ),
            ]
            .spacing(8)
            .into(),
        }
    }
}

/* ---------------------------------- helpers --------------------------------- */

/// A labelled form control.
fn field<'a>(label: &'a str, control: Element<'a, Message>) -> Element<'a, Message> {
    column![
        text(label).size(12).color(theme::tokens().text_muted),
        control,
    ]
    .spacing(4)
    .width(Length::Fill)
    .into()
}

/// A quiet secondary action.
fn ghost(label: &'static str, message: Option<Message>) -> Element<'static, Message> {
    button(text(label).size(12))
        .padding([6, 10])
        .style(theme::ghost_button)
        .on_press_maybe(message)
        .into()
}

/// The accent action.
fn primary(label: &'static str, message: Option<Message>) -> Element<'static, Message> {
    button(text(label).size(12))
        .padding([7, 12])
        .style(theme::primary_button)
        .on_press_maybe(message)
        .into()
}

/// A hairline divider between the list and the form.
fn divider() -> Element<'static, Message> {
    container(text(""))
        .width(Length::Fill)
        .height(Length::Fixed(1.0))
        .style(theme::divider_style)
        .into()
}

/// A [`Message::DraftNodeEdit`] for `path`.
fn node_message(path: &[usize], action: NodeAction) -> Message {
    Message::DraftNodeEdit {
        path: path.to_vec(),
        action,
    }
}

/// The path under a NOT node.
fn not_path(path: &[usize]) -> Vec<usize> {
    let mut child = path.to_vec();
    child.push(0);
    child
}

/// A text-input handler that writes one string action at `path`.
fn draft_input(
    path: &[usize],
    action: fn(String) -> NodeAction,
) -> impl Fn(String) -> Message + 'static {
    let path = path.to_vec();
    move |value| Message::DraftNodeEdit {
        path: path.clone(),
        action: action(value),
    }
}

/// `NodeAction::Value` as a constructor for [`draft_input`].
#[allow(clippy::unnecessary_wraps)]
fn value_action(value: String) -> NodeAction {
    NodeAction::Value(value)
}

/* ----------------------------------- wire ----------------------------------- */

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CategoryEnvelope {
    category: Category,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuleEnvelope {
    rule: Rule,
}

#[derive(Debug, Clone, Deserialize)]
struct OkResponse {
    ok: bool,
}

async fn fetch_categories(client: ApiClient) -> Result<Box<CategoryListResponse>, String> {
    client
        .get_json::<CategoryListResponse>("/api/categories")
        .await
        .map(Box::new)
        .map_err(|error| error.to_string())
}

async fn fetch_rules(client: ApiClient) -> Result<Box<RuleListResponse>, String> {
    client
        .get_json::<RuleListResponse>("/api/rules")
        .await
        .map(Box::new)
        .map_err(|error| error.to_string())
}

async fn create_category(
    client: ApiClient,
    input: CreateCategoryInput,
) -> Result<Box<Category>, String> {
    client
        .post_json::<_, CategoryEnvelope>("/api/categories", &input)
        .await
        .map(|envelope| Box::new(envelope.category))
        .map_err(|error| error.to_string())
}

async fn update_category(
    client: ApiClient,
    id: String,
    input: UpdateCategoryInput,
) -> Result<Box<Category>, String> {
    client
        .patch_json::<_, CategoryEnvelope>(
            &format!("/api/categories/{}", path_segment(&id)),
            &input,
        )
        .await
        .map(|envelope| Box::new(envelope.category))
        .map_err(|error| error.to_string())
}

/// Deletes the category only against the explicitly confirmed preview.
async fn delete_category(client: ApiClient, id: String, revision: String) -> Result<(), String> {
    let path = format!(
        "/api/categories/{}/deletion?confirm=true&revision={}",
        path_segment(&id),
        path_segment(&revision)
    );
    let response = client
        .delete_json::<OkResponse>(&path)
        .await
        .map_err(|error| error.to_string())?;
    if response.ok {
        Ok(())
    } else {
        Err("服务端未确认删除。".to_owned())
    }
}

async fn create_rule(client: ApiClient, input: CreateRuleInput) -> Result<Box<Rule>, String> {
    client
        .post_json::<_, RuleEnvelope>("/api/rules", &input)
        .await
        .map(|envelope| Box::new(envelope.rule))
        .map_err(|error| error.to_string())
}

async fn update_rule(
    client: ApiClient,
    id: String,
    input: UpdateRuleInput,
) -> Result<Box<Rule>, String> {
    client
        .patch_json::<_, RuleEnvelope>(&format!("/api/rules/{}", path_segment(&id)), &input)
        .await
        .map(|envelope| Box::new(envelope.rule))
        .map_err(|error| error.to_string())
}

async fn delete_rule(client: ApiClient, id: String) -> Result<(), String> {
    let response = client
        .delete_json::<OkResponse>(&format!("/api/rules/{}", path_segment(&id)))
        .await
        .map_err(|error| error.to_string())?;
    if response.ok {
        Ok(())
    } else {
        Err("服务端未确认删除。".to_owned())
    }
}

async fn reorder_rules(
    client: ApiClient,
    input: ReorderRulesInput,
) -> Result<Box<RuleListResponse>, String> {
    client
        .post_json::<_, RuleListResponse>("/api/rules/reorder", &input)
        .await
        .map(Box::new)
        .map_err(|error| error.to_string())
}

/* ----------------------------------- tests ---------------------------------- */

#[cfg(test)]
mod tests {
    use super::*;
    use mc_shared::rules::RuleTree;

    fn leaf(field: RuleField, op: RuleOperator, value: Option<RuleValue>) -> RuleNode {
        RuleNode::Field(FieldLeaf {
            field,
            op,
            value,
            which: None,
        })
    }

    fn rule(id: &str, tree: RuleNode, order: i32) -> Rule {
        Rule {
            id: id.to_owned(),
            name: "规则".to_owned(),
            category_id: "cat".to_owned(),
            tree,
            enabled: true,
            order,
        }
    }

    fn draft(tree: DraftNode) -> RuleDraft {
        RuleDraft {
            id: None,
            name: "新规则".to_owned(),
            category_id: "cat".to_owned(),
            enabled: true,
            tree,
        }
    }

    /* -------------------------------- vocabulary ------------------------------- */

    #[test]
    fn the_date_field_offers_every_c3_date_operator() {
        let allowed = RuleField::Date.allowed_ops();
        for operator in [
            RuleOperator::Before,
            RuleOperator::After,
            RuleOperator::Between,
            RuleOperator::On,
            RuleOperator::OnOrAfter,
            RuleOperator::OnOrBefore,
            RuleOperator::Today,
            RuleOperator::LastNDays,
            RuleOperator::ThisWeek,
            RuleOperator::NextWeek,
            RuleOperator::ThisMonth,
        ] {
            assert!(allowed.contains(&operator), "{operator} missing");
        }
        assert!(!allowed.contains(&RuleOperator::Equals));
    }

    #[test]
    fn every_picker_label_is_non_empty_cjk_text() {
        for field in RuleField::ALL {
            assert!(!field_label(field).is_empty());
        }
        for operator in RuleOperator::ALL {
            assert!(!operator_label(operator).is_empty());
        }
        assert_eq!(date_basis_label(DateBasis::Sent), "发送时间");
        assert_eq!(section_titles(), ("分类", "规则"));
    }

    fn section_titles() -> (&'static str, &'static str) {
        (Section::Categories.title(), Section::Rules.title())
    }

    /* --------------------------------- tree edits ------------------------------ */

    #[test]
    fn wrapping_and_adding_builds_the_expected_tree() {
        let mut tree = DraftNode::default_field();
        apply_action(&mut tree, &[], &NodeAction::WrapAnd).expect("wrap");
        apply_action(&mut tree, &[], &NodeAction::AddField).expect("add field");
        apply_action(&mut tree, &[], &NodeAction::AddSemantic).expect("add semantic");
        apply_action(&mut tree, &[0], &NodeAction::WrapNot).expect("not");
        apply_action(&mut tree, &[0, 0], &NodeAction::Value("进度".to_owned())).expect("value");
        apply_action(&mut tree, &[1], &NodeAction::Value("账单".to_owned())).expect("value");
        apply_action(
            &mut tree,
            &[2],
            &NodeAction::SemanticExpr("正文在催进度".to_owned()),
        )
        .expect("expr");

        let node = tree.to_node().expect("valid tree");
        let RuleNode::And(group) = &node else {
            panic!("root must be AND");
        };
        assert_eq!(group.children.len(), 3);
        assert!(matches!(group.children[0], RuleNode::Not(_)));
        assert!(matches!(group.children[1], RuleNode::Field(_)));
        assert!(matches!(group.children[2], RuleNode::Semantic(_)));
    }

    #[test]
    fn a_leaf_edit_writes_through_the_path() {
        let mut tree = DraftNode::And(vec![
            DraftNode::default_field(),
            DraftNode::default_semantic(),
        ]);

        apply_action(&mut tree, &[0], &NodeAction::Field(RuleField::From)).expect("field");
        apply_action(&mut tree, &[0], &NodeAction::Operator(RuleOperator::Equals)).expect("op");
        apply_action(&mut tree, &[0], &NodeAction::Value("a@b.c".to_owned())).expect("value");
        apply_action(
            &mut tree,
            &[1],
            &NodeAction::SemanticExpr("正文在催进度".to_owned()),
        )
        .expect("expr");

        let RuleNode::And(group) = tree.to_node().expect("valid") else {
            panic!("AND");
        };
        let RuleNode::Field(field) = &group.children[0] else {
            panic!("field");
        };
        assert_eq!(field.field, RuleField::From);
        assert_eq!(field.op, RuleOperator::Equals);
        assert_eq!(field.value, Some(RuleValue::String("a@b.c".to_owned())));
        assert_eq!(
            group.children[1],
            RuleNode::Semantic(SemanticLeaf {
                expr: "正文在催进度".to_owned()
            })
        );
    }

    #[test]
    fn removing_a_group_child_keeps_the_group_non_empty() {
        let mut tree = DraftNode::Or(vec![DraftNode::default_field(), DraftNode::default_field()]);
        remove_node(&mut tree, &[0]).expect("remove one");
        assert!(remove_node(&mut tree, &[0]).is_err(), "last child stays");
        assert!(remove_node(&mut tree, &[]).is_err(), "root stays");
    }

    #[test]
    fn the_depth_ceiling_refuses_the_ninth_logical_layer() {
        // Eight nested NOTs reach the frozen ceiling; one more would exceed it.
        let mut tree = DraftNode::default_field();
        for _ in 0..RULE_MAX_DEPTH {
            apply_action(&mut tree, &[], &NodeAction::WrapNot).expect("wrap");
        }
        assert_eq!(tree.depth(), RULE_MAX_DEPTH);
        let mut next = tree.clone();
        apply_action(&mut next, &[], &NodeAction::WrapNot).expect("edit applies");
        assert!(next.depth() > RULE_MAX_DEPTH);
    }

    /* -------------------------------- validation ------------------------------- */

    #[test]
    fn a_blank_string_value_is_refused_with_its_path() {
        let mut tree = DraftNode::default_field();
        apply_action(&mut tree, &[], &NodeAction::Value("   ".to_owned())).expect("value");
        let error = tree.to_node().expect_err("blank value");
        assert!(error.contains("children") || error.contains("匹配内容"));
    }

    #[test]
    fn a_semantic_expression_needs_two_characters() {
        let mut tree = DraftNode::default_semantic();
        apply_action(&mut tree, &[], &NodeAction::SemanticExpr("a".to_owned())).expect("expr");
        assert!(tree.to_node().is_err());

        apply_action(&mut tree, &[], &NodeAction::SemanticExpr("催办".to_owned())).expect("expr");
        assert!(tree.to_node().is_ok());
    }

    #[test]
    fn between_needs_both_endpoints() {
        let mut tree = DraftNode::default_field();
        apply_action(
            &mut tree,
            &[],
            &NodeAction::Field(RuleField::AttachmentSize),
        )
        .expect("field");
        apply_action(&mut tree, &[], &NodeAction::Operator(RuleOperator::Gt)).expect("op");
        apply_action(&mut tree, &[], &NodeAction::Value("10".to_owned())).expect("value");
        assert!(tree.to_node().is_ok());

        apply_action(&mut tree, &[], &NodeAction::Field(RuleField::Date)).expect("date");
        apply_action(&mut tree, &[], &NodeAction::Operator(RuleOperator::Between))
            .expect("between");
        assert!(tree.to_node().is_err(), "blank range");

        apply_action(
            &mut tree,
            &[],
            &NodeAction::RangeFrom("2026-11-01".to_owned()),
        )
        .expect("from");
        apply_action(
            &mut tree,
            &[],
            &NodeAction::RangeTo("2026-11-30".to_owned()),
        )
        .expect("to");
        assert!(tree.to_node().is_ok());
    }

    #[test]
    fn last_n_days_is_bounded() {
        let mut tree = DraftNode::default_field();
        apply_action(&mut tree, &[], &NodeAction::Field(RuleField::Date)).expect("date");
        apply_action(
            &mut tree,
            &[],
            &NodeAction::Operator(RuleOperator::LastNDays),
        )
        .expect("op");

        apply_action(&mut tree, &[], &NodeAction::Value("0".to_owned())).expect("value");
        assert!(tree.to_node().is_err());
        apply_action(&mut tree, &[], &NodeAction::Value("30".to_owned())).expect("value");
        assert!(tree.to_node().is_ok());
    }

    #[test]
    fn the_field_change_keeps_the_operator_legal() {
        let mut field = DraftField {
            field: RuleField::Subject,
            op: RuleOperator::Contains,
            value: "x".to_owned(),
            range_from: String::new(),
            range_to: String::new(),
            which: DateBasis::Sent,
        };
        field.select_field(RuleField::Date);
        assert!(RuleField::Date.allowed_ops().contains(&field.op));
        assert_eq!(field.which, DateBasis::Sent);

        field.select_operator(RuleOperator::Today);
        assert_eq!(field.op.value_kind(), RuleValueKind::None);
        assert_eq!(field.to_leaf("").expect("no value").value, None);
    }

    /* --------------------------- save / read-back ------------------------------ */

    #[test]
    fn the_wire_round_trip_preserves_the_tree() {
        let mut tree = DraftNode::default_field();
        apply_action(&mut tree, &[], &NodeAction::Field(RuleField::Date)).expect("field");
        apply_action(&mut tree, &[], &NodeAction::Operator(RuleOperator::On)).expect("op");
        apply_action(&mut tree, &[], &NodeAction::Value("2026-11-12".to_owned())).expect("value");
        apply_action(&mut tree, &[], &NodeAction::WrapNot).expect("not");

        let sent = tree.to_node().expect("valid");
        let document = RuleTree::new(sent.clone());
        let stored: RuleNode =
            serde_json::from_str(&serde_json::to_string(&document.to_wire()).expect("json"))
                .expect("parse");
        assert_eq!(stored, sent);

        let draft = DraftNode::from_node(&stored);
        assert_eq!(draft.to_node().expect("re-parse"), sent);
    }

    #[test]
    fn a_date_rule_round_trips_through_save_and_read_back() {
        let mut draft = draft(DraftNode::default_field());
        apply_action(&mut draft.tree, &[], &NodeAction::Field(RuleField::Date)).expect("field");
        apply_action(
            &mut draft.tree,
            &[],
            &NodeAction::Operator(RuleOperator::OnOrAfter),
        )
        .expect("op");
        apply_action(
            &mut draft.tree,
            &[],
            &NodeAction::Value("2026-11-12".to_owned()),
        )
        .expect("value");
        apply_action(
            &mut draft.tree,
            &[],
            &NodeAction::Which(DateBasis::Received),
        )
        .expect("which");

        let sent = draft.tree.to_node().expect("valid date rule");
        let json = serde_json::to_value(&sent).expect("wire json");
        assert_eq!(json["op"], serde_json::json!("on_or_after"));
        assert_eq!(json["which"], serde_json::json!("received"));
        assert_eq!(json["value"], serde_json::json!("2026-11-12"));

        let read_back: RuleNode = serde_json::from_value(json).expect("parses back");
        assert_eq!(read_back, sent);
        assert_eq!(
            DraftNode::from_node(&read_back).to_node().expect("draft"),
            sent
        );
    }

    #[test]
    fn a_matching_read_back_is_a_success_notice() {
        let sent = leaf(
            RuleField::Subject,
            RuleOperator::Contains,
            Some(RuleValue::String("进度".to_owned())),
        );
        let mut page = RulesPage::new(None);
        page.pending_tree = Some(sent.clone());

        let _ = page.update(Message::RuleSaved(Ok(Box::new(rule(
            "r1",
            sent.clone(),
            1,
        )))));
        let _ = page.update(Message::RulesLoaded(Ok(Box::new(RuleListResponse {
            items: vec![rule("r1", sent, 1)],
        }))));

        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Success));
        assert_eq!(page.rules().len(), 1);
    }

    #[test]
    fn a_divergent_read_back_is_a_warning() {
        let sent = leaf(
            RuleField::Subject,
            RuleOperator::Contains,
            Some(RuleValue::String("进度".to_owned())),
        );
        let stored = leaf(
            RuleField::Subject,
            RuleOperator::Equals,
            Some(RuleValue::String("进度".to_owned())),
        );
        let mut page = RulesPage::new(None);
        page.pending_tree = Some(sent);

        let _ = page.update(Message::RuleSaved(Ok(Box::new(rule(
            "r1",
            stored.clone(),
            1,
        )))));
        let _ = page.update(Message::RulesLoaded(Ok(Box::new(RuleListResponse {
            items: vec![rule("r1", stored, 1)],
        }))));

        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Warning));
    }

    /* -------------------------------- categories ------------------------------- */

    #[test]
    fn a_cascade_delete_error_asks_for_confirmation() {
        let mut page = RulesPage::new(None);
        page.categories = vec![Category {
            id: "cat".to_owned(),
            name: "工作".to_owned(),
            enter_todo: true,
            broadcast: false,
        }];

        let _ = page.update(Message::CategoryDeleted {
            id: "cat".to_owned(),
            result: Err("该分类下还有 1 条规则，确认后一并删除".to_owned()),
        });

        assert!(page.confirm_delete.is_some());

        let _ = page.update(Message::CategoryDeleted {
            id: "cat".to_owned(),
            result: Ok(()),
        });
        assert!(page.confirm_delete.is_none());
        assert!(page.categories().is_empty());
    }

    #[test]
    fn the_uncategorized_bucket_cannot_be_created() {
        let mut page = RulesPage::new(None);
        page.category_name = UNCATEGORIZED_NAME.to_owned();

        let _ = page.update(Message::CategorySubmitted);

        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
        assert!(page.categories().is_empty());
    }

    #[test]
    fn a_missing_client_surfaces_offline_instead_of_loading_forever() {
        let mut page = RulesPage::new(None);
        let _ = page.load();

        assert!(page.loaded);
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
    }

    #[test]
    fn creating_a_rule_without_a_category_is_refused() {
        let mut page = RulesPage::new(None);
        let _ = page.update(Message::RuleCreateRequested);

        assert!(page.draft().is_none());
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
    }

    #[test]
    fn the_draft_depth_gate_reports_rather_than_truncating() {
        let mut page = RulesPage::new(None);
        page.draft = Some(draft(DraftNode::default_field()));
        let mut tree = DraftNode::default_field();
        for _ in 0..RULE_MAX_DEPTH {
            apply_action(&mut tree, &[], &NodeAction::WrapNot).expect("wrap");
        }
        page.draft.as_mut().expect("draft").tree = tree;

        let _ = page.update(Message::DraftNodeEdit {
            path: Vec::new(),
            action: NodeAction::WrapNot,
        });

        assert_eq!(page.draft().expect("draft").tree.depth(), RULE_MAX_DEPTH);
        assert_eq!(page.notice().map(Notice::severity), Some(Severity::Danger));
    }
}
