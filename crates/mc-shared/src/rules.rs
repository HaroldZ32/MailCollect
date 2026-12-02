//! Rule model and predicate vocabulary shared by client and server.
//!
//! This is the Rust port of the frozen v1.1 contract in
//! `packages/shared/src/rules.ts`: node kinds, the 21 field names and the 19
//! operator names are reproduced exactly. The frozen C3 date extension adds
//! the `on`, `on_or_after`, `on_or_before`, `today`, `last_n_days`,
//! `this_week`, `next_week` and `this_month` operators, whose wire names are
//! written exactly as the requirement writes them.
//!
//! A condition tree is a **versioned document**:
//!
//! ```json
//! { "version": 1, "root": { "kind": "field", "field": "from", "op": "equals", "value": "a@b.c" } }
//! ```
//!
//! `root` holds the v1.1 JSON tree and `version` is [`RULE_AST_VERSION`]. The
//! M2 task-scope extension bumps the version instead of changing the database
//! schema, because the tree is persisted as JSON text.
//!
//! These types carry *shape*. Semantic validity (nesting depth, operator/value
//! compatibility, empty groups, empty semantic expressions) is enforced by
//! `mc_rules::parse` at the boundary.

use core::fmt;

use serde::{Deserialize, Serialize};

/// 条件树最大逻辑嵌套深度（AND/OR/NOT 的层数；叶子节点不计）。
pub const RULE_MAX_DEPTH: u8 = 8;

/// 当前 AST 文档版本。词汇表扩展时**只升版本，不改表结构**。
pub const RULE_AST_VERSION: u16 = 1;

/// `last_n_days` 允许的 N 下界（含）：需求 C3 二、运算符冻结为 1..=3650。
pub const RULE_LAST_N_DAYS_MIN: u64 = 1;

/// `last_n_days` 允许的 N 上界（含）：需求 C3 二、运算符冻结为 1..=3650。
pub const RULE_LAST_N_DAYS_MAX: u64 = 3650;

/// 生成一个 wire 枚举：serde 名称、`Display` 与 `from_wire` 全部来自同一张表，
/// 因此 JSON 名称与错误消息永远不会漂移。
macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident => $wire:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        $vis enum $name {
            $($(#[$variant_meta])* #[serde(rename = $wire)] $variant),+
        }

        impl $name {
            /// Wire 名称（规则 JSON 里出现的字符串）。
            #[must_use]
            pub const fn as_wire(&self) -> &'static str {
                match self {
                    $(Self::$variant => $wire),+
                }
            }

            /// 从 wire 名称还原；未知名称返回 `None`（调用方给类型化 issue）。
            #[must_use]
            pub fn from_wire(wire: &str) -> Option<Self> {
                match wire {
                    $($wire => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_wire())
            }
        }
    };
}

wire_enum! {
    /// 可寻址的邮件字段（冻结词表，21 项）：`to.count` / `cc.count` /
    /// `recipient.count` / `iAmInTo` / `from.isNoReply` 沿用 v1.1 命名。
    pub enum RuleField {
        From => "from",
        To => "to",
        Cc => "cc",
        Subject => "subject",
        Body => "body",
        Date => "date",
        ListId => "listId",
        Precedence => "precedence",
        AutoSubmitted => "autoSubmitted",
        HasAttachments => "hasAttachments",
        AttachmentName => "attachmentName",
        AttachmentMime => "attachmentMime",
        AttachmentSize => "attachmentSize",
        IsRead => "isRead",
        Folder => "folder",
        Account => "account",
        ToCount => "to.count",
        CcCount => "cc.count",
        RecipientCount => "recipient.count",
        IAmInTo => "iAmInTo",
        FromIsNoReply => "from.isNoReply",
    }
}

wire_enum! {
    /// 规则叶子比较操作符（27 项）：冻结 v1.1 的 19 个 + C3 日期扩展的 8 个。
    pub enum RuleOperator {
        Equals => "equals",
        NotEquals => "notEquals",
        Contains => "contains",
        NotContains => "notContains",
        WholeWord => "wholeWord",
        StartsWith => "startsWith",
        EndsWith => "endsWith",
        In => "in",
        Exists => "exists",
        NotExists => "notExists",
        Before => "before",
        After => "after",
        Between => "between",
        Gt => "gt",
        Lt => "lt",
        Gte => "gte",
        Lte => "lte",
        IsTrue => "isTrue",
        IsFalse => "isFalse",
        On => "on",
        OnOrAfter => "on_or_after",
        OnOrBefore => "on_or_before",
        Today => "today",
        LastNDays => "last_n_days",
        ThisWeek => "this_week",
        NextWeek => "next_week",
        ThisMonth => "this_month",
    }
}

/// 字段值类别（UI 据此选择值输入控件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleFieldKind {
    /// 文本字段。
    String,
    /// 数值字段。
    Number,
    /// 日期字段（发送/接收时刻）。
    Date,
    /// 布尔字段。
    Boolean,
}

/// 操作符要求的字面值语法类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RuleValueKind {
    /// 不带值。
    None,
    /// 非空字符串。
    String,
    /// 有限数字。
    Number,
    /// ISO 日期字符串（`YYYY-MM-DD` 或 RFC3339）。
    Date,
    /// 非空字符串列表。
    StringList,
    /// `{ from, to }` 两个 ISO 日期。
    DateRange,
}

/// `date` 字段比较的是发送日期还是接收日期；缺省 `sent`（Date 头）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DateBasis {
    /// RFC 5322 `Date` 头（缺失/非法时回退接收时间）。
    Sent,
    /// 入库/服务器接收时间。
    Received,
}

const STRING_OPS: &[RuleOperator] = &[
    RuleOperator::Equals,
    RuleOperator::NotEquals,
    RuleOperator::Contains,
    RuleOperator::NotContains,
    RuleOperator::WholeWord,
    RuleOperator::StartsWith,
    RuleOperator::EndsWith,
    RuleOperator::In,
    RuleOperator::Exists,
    RuleOperator::NotExists,
];

const DATE_OPS: &[RuleOperator] = &[
    RuleOperator::Before,
    RuleOperator::After,
    RuleOperator::Between,
    RuleOperator::Exists,
    RuleOperator::NotExists,
    RuleOperator::On,
    RuleOperator::OnOrAfter,
    RuleOperator::OnOrBefore,
    RuleOperator::Today,
    RuleOperator::LastNDays,
    RuleOperator::ThisWeek,
    RuleOperator::NextWeek,
    RuleOperator::ThisMonth,
];

const NUMBER_OPS: &[RuleOperator] = &[
    RuleOperator::Gt,
    RuleOperator::Lt,
    RuleOperator::Gte,
    RuleOperator::Lte,
    RuleOperator::Exists,
    RuleOperator::NotExists,
];

const BOOLEAN_OPS: &[RuleOperator] = &[
    RuleOperator::IsTrue,
    RuleOperator::IsFalse,
    RuleOperator::Exists,
    RuleOperator::NotExists,
];

impl RuleField {
    /// 词表顺序的全部字段（UI 选择器与穷尽测试共用）。
    pub const ALL: [Self; 21] = [
        Self::From,
        Self::To,
        Self::Cc,
        Self::Subject,
        Self::Body,
        Self::Date,
        Self::ListId,
        Self::Precedence,
        Self::AutoSubmitted,
        Self::HasAttachments,
        Self::AttachmentName,
        Self::AttachmentMime,
        Self::AttachmentSize,
        Self::IsRead,
        Self::Folder,
        Self::Account,
        Self::ToCount,
        Self::CcCount,
        Self::RecipientCount,
        Self::IAmInTo,
        Self::FromIsNoReply,
    ];

    /// 字段携带的值类别。
    #[must_use]
    pub const fn kind(self) -> RuleFieldKind {
        match self {
            Self::From
            | Self::To
            | Self::Cc
            | Self::Subject
            | Self::Body
            | Self::ListId
            | Self::Precedence
            | Self::AutoSubmitted
            | Self::AttachmentName
            | Self::AttachmentMime
            | Self::Folder
            | Self::Account => RuleFieldKind::String,
            Self::Date => RuleFieldKind::Date,
            Self::AttachmentSize | Self::ToCount | Self::CcCount | Self::RecipientCount => {
                RuleFieldKind::Number
            }
            Self::HasAttachments | Self::IsRead | Self::IAmInTo | Self::FromIsNoReply => {
                RuleFieldKind::Boolean
            }
        }
    }

    /// 该字段接受的操作符（冻结 v1.1 表 + C3 日期扩展）。
    #[must_use]
    pub const fn allowed_ops(self) -> &'static [RuleOperator] {
        match self.kind() {
            RuleFieldKind::String => STRING_OPS,
            RuleFieldKind::Date => DATE_OPS,
            RuleFieldKind::Number => NUMBER_OPS,
            RuleFieldKind::Boolean => BOOLEAN_OPS,
        }
    }
}

impl RuleOperator {
    /// 全部操作符（词表顺序）。
    pub const ALL: [Self; 27] = [
        Self::Equals,
        Self::NotEquals,
        Self::Contains,
        Self::NotContains,
        Self::WholeWord,
        Self::StartsWith,
        Self::EndsWith,
        Self::In,
        Self::Exists,
        Self::NotExists,
        Self::Before,
        Self::After,
        Self::Between,
        Self::Gt,
        Self::Lt,
        Self::Gte,
        Self::Lte,
        Self::IsTrue,
        Self::IsFalse,
        Self::On,
        Self::OnOrAfter,
        Self::OnOrBefore,
        Self::Today,
        Self::LastNDays,
        Self::ThisWeek,
        Self::NextWeek,
        Self::ThisMonth,
    ];

    /// 操作符要求的字面值类别。
    #[must_use]
    pub const fn value_kind(self) -> RuleValueKind {
        match self {
            Self::Equals
            | Self::NotEquals
            | Self::Contains
            | Self::NotContains
            | Self::WholeWord
            | Self::StartsWith
            | Self::EndsWith => RuleValueKind::String,
            Self::In => RuleValueKind::StringList,
            Self::Gt | Self::Lt | Self::Gte | Self::Lte | Self::LastNDays => RuleValueKind::Number,
            Self::Before | Self::After | Self::On | Self::OnOrAfter | Self::OnOrBefore => {
                RuleValueKind::Date
            }
            Self::Between => RuleValueKind::DateRange,
            Self::Exists
            | Self::NotExists
            | Self::IsTrue
            | Self::IsFalse
            | Self::Today
            | Self::ThisWeek
            | Self::NextWeek
            | Self::ThisMonth => RuleValueKind::None,
        }
    }
}

/// 叶子字面值：JSON 字符串 / 数字 / 布尔 / 字符串数组 / `{ from, to }`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RuleValue {
    /// JSON 字符串。
    String(String),
    /// JSON 数字（保留原始文本形态，整数不会变成 `1.0`）。
    Number(serde_json::Number),
    /// JSON 布尔。
    Bool(bool),
    /// JSON 字符串数组（`in` 操作符）。
    StringList(Vec<String>),
    /// ISO 日期区间（`between` 操作符）。
    DateRange(DateRange),
}

/// `between` 的两个 ISO 日期端点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DateRange {
    /// 区间起点（含）。
    pub from: String,
    /// 区间终点（含）。
    pub to: String,
}

/// 字段叶子：代码精确判定，零模型调用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldLeaf {
    /// 被比较的字段。
    pub field: RuleField,
    /// 比较操作符。
    pub op: RuleOperator,
    /// 操作符要求的字面值；`exists` / `notExists` / `isTrue` / `isFalse` /
    /// 相对日期操作符不带值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<RuleValue>,
    /// 仅 `date` 字段使用；缺省按 `sent` 解释。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub which: Option<DateBasis>,
}

/// 语义叶子：自然语言谓词，由模型判定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticLeaf {
    /// 自然语言谓词，例如「正文在催进度」。
    pub expr: String,
}

/// `AND` 分组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AndNode {
    /// 子条件，按求值顺序排列；空分组由校验拒绝。
    pub children: Vec<RuleNode>,
}

/// `OR` 分组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrNode {
    /// 子条件，按求值顺序排列；空分组由校验拒绝。
    pub children: Vec<RuleNode>,
}

/// `NOT` 取反。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotNode {
    /// 被取反的子条件。
    pub child: Box<RuleNode>,
}

/// 条件树节点：字段叶子 / 语义叶子 / 逻辑节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum RuleNode {
    /// 字段叶子。
    Field(FieldLeaf),
    /// 语义叶子。
    Semantic(SemanticLeaf),
    /// `and` 分组。
    And(AndNode),
    /// `or` 分组。
    Or(OrNode),
    /// `not` 取反。
    Not(NotNode),
}

impl RuleNode {
    /// 逻辑嵌套深度：AND/OR/NOT 计 1，叶子计 0。
    #[must_use]
    pub fn depth(&self) -> u8 {
        match self {
            Self::Field(_) | Self::Semantic(_) => 0,
            Self::Not(node) => node.child.depth().saturating_add(1),
            Self::And(node) => node
                .children
                .iter()
                .map(Self::depth)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
            Self::Or(node) => node
                .children
                .iter()
                .map(Self::depth)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        }
    }
}

/// 版本化的条件树文档 —— **存储专用形态**。
///
/// - 存储形态（DB 的 tree JSON / seed 哈希）永远带版本：
///   `{ "version": 1, "root": { .. } }`，因此 M2 扩展只升版本、不需要 DB 迁移。
/// - HTTP wire 形态是**裸 v1.1 节点** [`RuleNode`]（`docs/rust/API_CONTRACT.md`
///   R15：`Rule.tree` / `CreateRuleInput.tree` / `UpdateRuleInput.tree` 都是
///   `RuleNode`）；服务端在存取边界用 [`RuleTree::to_wire`] /
///   [`RuleTree::from_wire`] 转换，不要把本类型直接放到 wire 上。
///
/// 反序列化刻意宽松：同时接受存储信封与裸 v1.1 节点（裸节点按
/// [`RULE_AST_VERSION`] 解释），让存储读取路径与旧数据都能解析。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleTree {
    /// AST 文档版本，见 [`RULE_AST_VERSION`]。
    pub version: u16,
    /// v1.1 条件树根节点。
    pub root: RuleNode,
}

impl<'de> Deserialize<'de> for RuleTree {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RuleTreeWire {
            Document { version: u16, root: RuleNode },
            Node(RuleNode),
        }

        match RuleTreeWire::deserialize(deserializer)? {
            RuleTreeWire::Document { version, root } => Ok(Self { version, root }),
            RuleTreeWire::Node(root) => Ok(Self {
                version: RULE_AST_VERSION,
                root,
            }),
        }
    }
}

impl RuleTree {
    /// 以当前 AST 版本构造文档。
    #[must_use]
    pub fn new(root: RuleNode) -> Self {
        Self {
            version: RULE_AST_VERSION,
            root,
        }
    }

    /// Wire 形态：裸 v1.1 节点（HTTP 响应/输入，见 API 契约 R15）。
    #[must_use]
    pub fn to_wire(&self) -> RuleNode {
        self.root.clone()
    }

    /// 从裸 v1.1 节点构造当前版本的文档（HTTP 输入 / 存储读取）。
    ///
    /// 这是 [`RuleTree::to_wire`] 的逆操作；裸节点上的非法内容留给
    /// `mc_rules::parse` 的类型化校验处理。
    #[must_use]
    pub fn from_wire(root: RuleNode) -> Self {
        Self {
            version: RULE_AST_VERSION,
            root,
        }
    }

    /// 逻辑嵌套深度（叶子记 0）。
    #[must_use]
    pub fn depth(&self) -> u8 {
        self.root.depth()
    }
}

/// 校验 issue 的类别（冻结 v1.1 的 7 类 + 版本扩展 1 类）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleIssueCode {
    /// 形状非法（未知节点/字段/操作符、类型错位等）。
    InvalidShape,
    /// 字段不支持该操作符。
    OperatorNotAllowed,
    /// 操作符需要值但缺失。
    ValueMissing,
    /// 值与操作符要求的类别不符。
    ValueTypeMismatch,
    /// 逻辑嵌套深度超过 [`RULE_MAX_DEPTH`]。
    DepthExceeded,
    /// AND/OR 分组为空。
    EmptyGroup,
    /// 语义叶子表达式为空或过短。
    EmptySemanticExpression,
    /// 不支持的 AST 文档版本。
    UnsupportedVersion,
}

impl RuleIssueCode {
    /// 稳定 wire 名称（与该枚举的 serde 序列化一致）。
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::InvalidShape => "invalid_shape",
            Self::OperatorNotAllowed => "operator_not_allowed",
            Self::ValueMissing => "value_missing",
            Self::ValueTypeMismatch => "value_type_mismatch",
            Self::DepthExceeded => "depth_exceeded",
            Self::EmptyGroup => "empty_group",
            Self::EmptySemanticExpression => "empty_semantic_expression",
            Self::UnsupportedVersion => "unsupported_version",
        }
    }
}

impl fmt::Display for RuleIssueCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// 一条类型化的校验 issue；`path` 形如 `children.0.op`，根节点为空串。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleIssue {
    /// 从树根起的点分路径。
    pub path: String,
    /// 类型化错误码。
    pub code: RuleIssueCode,
    /// 人类可读消息（中文，与冻结 spec 一致）。
    pub message: String,
}

impl RuleIssue {
    /// 构造一条 issue。
    #[must_use]
    pub fn new(path: impl Into<String>, code: RuleIssueCode, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            code,
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabulary_sizes_are_frozen() {
        assert_eq!(RULE_MAX_DEPTH, 8);
        assert_eq!(RULE_AST_VERSION, 1);
        assert_eq!(RuleField::ALL.len(), 21);
        assert_eq!(RuleOperator::ALL.len(), 27);
    }

    #[test]
    fn every_operator_appears_in_some_field() {
        for operator in RuleOperator::ALL {
            assert!(
                RuleField::ALL
                    .iter()
                    .any(|field| field.allowed_ops().contains(&operator)),
                "operator {operator} is not allowed on any field"
            );
        }
        for field in RuleField::ALL {
            assert!(
                !field.allowed_ops().is_empty(),
                "field {field} has no operators"
            );
            for operator in field.allowed_ops() {
                assert!(
                    RuleOperator::ALL.contains(operator),
                    "operator {operator} outside vocabulary"
                );
            }
        }
    }

    #[test]
    fn wire_names_round_trip_through_serde() {
        for field in RuleField::ALL {
            let json = serde_json::to_string(&field).expect("field serializes");
            assert_eq!(json, format!("\"{}\"", field.as_wire()));
            assert_eq!(RuleField::from_wire(field.as_wire()), Some(field));
            let back: RuleField = serde_json::from_str(&json).expect("field parses");
            assert_eq!(back, field);
        }
        for operator in RuleOperator::ALL {
            let json = serde_json::to_string(&operator).expect("operator serializes");
            assert_eq!(json, format!("\"{}\"", operator.as_wire()));
            assert_eq!(RuleOperator::from_wire(operator.as_wire()), Some(operator));
            let back: RuleOperator = serde_json::from_str(&json).expect("operator parses");
            assert_eq!(back, operator);
        }
    }

    #[test]
    fn frozen_and_extended_wire_names_are_exact() {
        assert_eq!(RuleOperator::NotEquals.as_wire(), "notEquals");
        assert_eq!(RuleOperator::WholeWord.as_wire(), "wholeWord");
        assert_eq!(RuleOperator::StartsWith.as_wire(), "startsWith");
        assert_eq!(RuleOperator::LastNDays.as_wire(), "last_n_days");
        assert_eq!(RuleOperator::OnOrAfter.as_wire(), "on_or_after");
        assert_eq!(RuleOperator::ThisMonth.as_wire(), "this_month");
        assert_eq!(RuleField::ListId.as_wire(), "listId");
        assert_eq!(RuleField::ToCount.as_wire(), "to.count");
        assert_eq!(RuleField::FromIsNoReply.as_wire(), "from.isNoReply");
        assert_eq!(RuleField::from_wire("no-such-field"), None);
        assert_eq!(RuleOperator::from_wire("no-such-operator"), None);
    }

    #[test]
    fn node_wire_shape_matches_the_frozen_spec() {
        let leaf = RuleNode::Field(FieldLeaf {
            field: RuleField::ToCount,
            op: RuleOperator::Gte,
            value: Some(RuleValue::Number(serde_json::Number::from(3))),
            which: None,
        });
        let json = serde_json::to_value(&leaf).expect("node serializes");
        assert_eq!(
            json,
            serde_json::json!({"kind": "field", "field": "to.count", "op": "gte", "value": 3})
        );
        let back: RuleNode = serde_json::from_value(json).expect("node parses");
        assert_eq!(back, leaf);

        let which = RuleNode::Field(FieldLeaf {
            field: RuleField::Date,
            op: RuleOperator::On,
            value: Some(RuleValue::String("2026-11-12".to_owned())),
            which: Some(DateBasis::Received),
        });
        let json = serde_json::to_value(&which).expect("date node serializes");
        assert_eq!(
            json,
            serde_json::json!({
                "kind": "field",
                "field": "date",
                "op": "on",
                "value": "2026-11-12",
                "which": "received"
            })
        );

        let semantic = RuleNode::Semantic(SemanticLeaf {
            expr: "正文在催进度".to_owned(),
        });
        assert_eq!(
            serde_json::to_value(&semantic).expect("semantic serializes"),
            serde_json::json!({"kind": "semantic", "expr": "正文在催进度"})
        );

        let group = RuleNode::Or(OrNode {
            children: vec![leaf, which, semantic],
        });
        let value = serde_json::to_value(&group).expect("group serializes");
        assert_eq!(value["kind"], serde_json::json!("or"));
        assert_eq!(value["children"].as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn untagged_value_variants_round_trip() {
        let cases = [
            (RuleValue::String("x".to_owned()), serde_json::json!("x")),
            (
                RuleValue::Number(serde_json::Number::from(42)),
                serde_json::json!(42),
            ),
            (RuleValue::Bool(true), serde_json::json!(true)),
            (
                RuleValue::StringList(vec!["a".to_owned(), "b".to_owned()]),
                serde_json::json!(["a", "b"]),
            ),
            (
                RuleValue::DateRange(DateRange {
                    from: "2026-11-01".to_owned(),
                    to: "2026-11-30".to_owned(),
                }),
                serde_json::json!({"from": "2026-11-01", "to": "2026-11-30"}),
            ),
        ];
        for (value, json) in cases {
            assert_eq!(
                serde_json::to_value(&value).expect("value serializes"),
                json
            );
            let back: RuleValue = serde_json::from_value(json).expect("value parses");
            assert_eq!(back, value);
        }
    }

    #[test]
    fn depth_counts_logical_nodes_only() {
        let leaf = RuleNode::Semantic(SemanticLeaf {
            expr: "x y".to_owned(),
        });
        assert_eq!(leaf.depth(), 0);
        let wrapped = RuleNode::Not(NotNode {
            child: Box::new(leaf),
        });
        assert_eq!(wrapped.depth(), 1);
        let group = RuleNode::And(AndNode {
            children: vec![wrapped.clone(), wrapped],
        });
        assert_eq!(group.depth(), 2);
        assert_eq!(RuleTree::new(group).depth(), 2);
    }

    #[test]
    fn tree_deserialization_accepts_document_and_legacy_node() {
        let document: RuleTree = serde_json::from_value(serde_json::json!({
            "version": 1,
            "root": {"kind": "semantic", "expr": "ab"}
        }))
        .expect("document parses");
        let semantic = RuleNode::Semantic(SemanticLeaf {
            expr: "ab".to_owned(),
        });
        assert_eq!(document, RuleTree::new(semantic.clone()));

        let legacy: RuleTree = serde_json::from_value(serde_json::json!({
            "kind": "semantic",
            "expr": "ab"
        }))
        .expect("legacy v1.1 node parses as version 1");
        assert_eq!(legacy, document);

        let future: RuleTree = serde_json::from_value(serde_json::json!({
            "version": 2,
            "root": {"kind": "semantic", "expr": "ab"}
        }))
        .expect("a future document still deserializes; validation rejects it later");
        assert_eq!(future.version, 2);
        assert_eq!(future.root, semantic);
    }

    #[test]
    fn storage_view_is_the_envelope_and_wire_view_is_the_bare_node() {
        let node = RuleNode::Field(FieldLeaf {
            field: RuleField::Subject,
            op: RuleOperator::Contains,
            value: Some(RuleValue::String("x".to_owned())),
            which: None,
        });
        let tree = RuleTree::from_wire(node.clone());
        assert_eq!(tree.version, RULE_AST_VERSION);
        assert_eq!(tree.to_wire(), node);
        assert_eq!(RuleTree::from_wire(tree.to_wire()), tree);

        // Storage JSON keeps the version envelope; the HTTP wire form is the
        // bare v1.1 node (API contract R15).
        let stored = serde_json::to_value(&tree).expect("storage serializes");
        assert_eq!(
            stored,
            serde_json::json!({
                "version": 1,
                "root": {"kind": "field", "field": "subject", "op": "contains", "value": "x"}
            })
        );
        let wire = serde_json::to_value(tree.to_wire()).expect("wire serializes");
        assert_eq!(
            wire,
            serde_json::json!({"kind": "field", "field": "subject", "op": "contains", "value": "x"})
        );
    }
}
