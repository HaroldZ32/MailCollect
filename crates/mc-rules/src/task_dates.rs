//! Validates and evaluates task date predicates with the mail calendar engine.

use mc_shared::domain::Task;
use mc_shared::rules::RULE_MAX_DEPTH;
use mc_shared::task_rules::{DATE_OPERATORS, TaskRuleNode};

use crate::date::{self, DateContext, DateError};

#[derive(Debug, thiserror::Error)]
#[error("{path}: invalid_task_date_rule: {message}")]
pub struct TaskTreeError {
    path: String,
    message: String,
}

/// Validate group depth, shape, and each operator and literal.
pub fn validate(tree: &TaskRuleNode, context: &DateContext) -> Result<(), TaskTreeError> {
    validate_node(tree, context, "$", 0)
}

fn validate_node(
    tree: &TaskRuleNode,
    context: &DateContext,
    path: &str,
    depth: usize,
) -> Result<(), TaskTreeError> {
    let issue = |message: String| TaskTreeError {
        path: path.to_owned(),
        message,
    };
    if let TaskRuleNode::Field { op, value, .. } = tree {
        if !DATE_OPERATORS.contains(op) {
            return Err(issue("任务日期字段不支持此操作符".to_owned()));
        }
        return date::evaluate(*op, value.as_ref(), None, context)
            .map(|_| ())
            .map_err(|error| issue(error.to_string()));
    }
    if depth >= usize::from(RULE_MAX_DEPTH) {
        return Err(issue("条件树深度超过 8".to_owned()));
    }
    match tree {
        TaskRuleNode::And { children } | TaskRuleNode::Or { children } => {
            if children.is_empty() {
                return Err(issue("条件组不能为空".to_owned()));
            }
            for (index, child) in children.iter().enumerate() {
                validate_node(
                    child,
                    context,
                    &format!("{path}.children[{index}]"),
                    depth + 1,
                )?;
            }
            Ok(())
        }
        TaskRuleNode::Not { child } => {
            validate_node(child, context, &format!("{path}.child"), depth + 1)
        }
        TaskRuleNode::Field { .. } => Ok(()),
    }
}

/// Evaluates a validated rule against stored timestamps only.
pub fn matches(tree: &TaskRuleNode, task: &Task, context: &DateContext) -> Result<bool, DateError> {
    match tree {
        TaskRuleNode::Field { field, op, value } => {
            date::evaluate_text(*op, value.as_ref(), field.timestamp(task), context)
        }
        TaskRuleNode::Not { child } => Ok(!matches(child, task, context)?),
        TaskRuleNode::And { children } => children.iter().try_fold(true, |result, child| {
            Ok(result & matches(child, task, context)?)
        }),
        TaskRuleNode::Or { children } => children.iter().try_fold(false, |result, child| {
            Ok(result | matches(child, task, context)?)
        }),
    }
}
