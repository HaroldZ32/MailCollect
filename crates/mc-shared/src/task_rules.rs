//! Task date rule wire types for API §15.8.

use serde::{Deserialize, Deserializer, Serialize};

use crate::api::TaskCounts;
use crate::domain::Task;
use crate::rules::{RuleOperator, RuleValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskDateField {
    #[serde(rename = "task.due_at")]
    Due,
    #[serde(rename = "task.start_at")]
    Start,
    #[serde(rename = "task.window_end")]
    WindowEnd,
}

impl TaskDateField {
    pub const ALL: [Self; 3] = [Self::Due, Self::Start, Self::WindowEnd];

    pub fn timestamp(self, task: &Task) -> Option<&str> {
        let time = task.time.as_ref()?;
        match self {
            Self::Due => time.due_at.as_deref(),
            Self::Start => time.window_start.as_deref(),
            Self::WindowEnd => time.window_end.as_deref(),
        }
    }
}

pub const DATE_OPERATORS: &[RuleOperator] = &[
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
];

fn present_value<'de, D: Deserializer<'de>>(input: D) -> Result<Option<RuleValue>, D::Error> {
    RuleValue::deserialize(input).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum TaskRuleNode {
    And {
        children: Vec<Self>,
    },
    Or {
        children: Vec<Self>,
    },
    Not {
        child: Box<Self>,
    },
    Field {
        field: TaskDateField,
        op: RuleOperator,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_value"
        )]
        value: Option<RuleValue>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRule {
    pub id: String,
    pub name: String,
    pub category_id: String,
    pub tree: TaskRuleNode,
    pub enabled: bool,
    pub order: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskRule {
    pub name: String,
    pub category_id: String,
    pub tree: TaskRuleNode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<TaskRuleNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRuleResponse {
    pub rule: TaskRule,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRuleList {
    pub items: Vec<TaskRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaggedTask {
    #[serde(flatten)]
    pub task: Task,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rule_category_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaggedTaskList {
    pub items: Vec<TaggedTask>,
    pub counts: TaskCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryDeletionPreview {
    pub category_id: String,
    pub mail_rule_count: u32,
    pub mail_label_count: u32,
    pub task_rule_count: u32,
    pub task_label_count: u32,
    pub revision: String,
}
