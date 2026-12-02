use std::fmt;

use iced::widget::{column, container, pick_list, row, space, text};
use iced::{Element, Length, Task};
use mc_shared::task_rules::{
    CreateTaskRule, DATE_OPERATORS, TaskDateField, TaskRule, TaskRuleList, TaskRuleNode,
    TaskRuleResponse, UpdateTaskRule,
};

use super::{
    DraftField, DraftNode, Message, NodeAction, Notice, OperatorChoice, RuleDraft, RulesPage,
    field, ghost, node_message, primary, value_parts,
};
use crate::net::{ApiClient, path_segment};
use crate::theme;
use mc_shared::rules::{DateBasis, RuleField, RuleOperator};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DateFieldChoice(TaskDateField);

fn label(field: TaskDateField) -> &'static str {
    match field {
        TaskDateField::Due => "到期日",
        TaskDateField::Start => "起始日",
        TaskDateField::WindowEnd => "窗口结束",
    }
}

impl fmt::Display for DateFieldChoice {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(label(self.0))
    }
}

pub(super) fn blank() -> DraftNode {
    DraftNode::TaskDate(
        DraftField {
            field: RuleField::Date,
            op: RuleOperator::On,
            value: String::new(),
            range_from: String::new(),
            range_to: String::new(),
            which: DateBasis::Sent,
        },
        TaskDateField::Due,
    )
}

fn read_node(tree: &TaskRuleNode) -> DraftNode {
    match tree {
        TaskRuleNode::Field { field, op, value } => {
            let (value, range_from, range_to) = value_parts(value.as_ref());
            DraftNode::TaskDate(
                DraftField {
                    field: RuleField::Date,
                    op: *op,
                    value,
                    range_from,
                    range_to,
                    which: DateBasis::Sent,
                },
                *field,
            )
        }
        TaskRuleNode::And { children } => DraftNode::And(children.iter().map(read_node).collect()),
        TaskRuleNode::Or { children } => DraftNode::Or(children.iter().map(read_node).collect()),
        TaskRuleNode::Not { child } => DraftNode::Not(Box::new(read_node(child))),
    }
}

fn write_node(tree: &DraftNode, path: &str) -> Result<TaskRuleNode, String> {
    let group = |children: &[DraftNode]| {
        children
            .iter()
            .enumerate()
            .map(|(index, child)| write_node(child, &super::child_path(path, index)))
            .collect::<Result<Vec<_>, _>>()
    };
    match tree {
        DraftNode::TaskDate(draft, field) => {
            let leaf = draft.to_leaf(path)?;
            Ok(TaskRuleNode::Field {
                field: *field,
                op: leaf.op,
                value: leaf.value,
            })
        }
        DraftNode::And(children) => Ok(TaskRuleNode::And {
            children: group(children)?,
        }),
        DraftNode::Or(children) => Ok(TaskRuleNode::Or {
            children: group(children)?,
        }),
        DraftNode::Not(child) => Ok(TaskRuleNode::Not {
            child: Box::new(write_node(child, &format!("{path}/not"))?),
        }),
        DraftNode::Field(_) | DraftNode::Semantic(_) => Err("任务规则只支持任务日期条件".into()),
    }
}

pub(super) fn summary(draft: &DraftField, field: TaskDateField) -> String {
    let condition = super::operator_label(draft.op);
    if draft.op == RuleOperator::Between {
        return format!(
            "{} {condition} {} 至 {}",
            label(field),
            draft.range_from,
            draft.range_to
        );
    }
    format!("{} {condition} {}", label(field), draft.value)
        .trim_end()
        .to_owned()
}

pub(super) async fn fetch(client: ApiClient) -> Result<Box<TaskRuleList>, String> {
    client
        .get_json::<TaskRuleList>("/api/rules/tasks")
        .await
        .map(Box::new)
        .map_err(|error| error.to_string())
}

pub(super) async fn remove(client: ApiClient, id: String) -> Result<(), String> {
    let response = client
        .delete_json::<super::OkResponse>(&format!("/api/rules/tasks/{}", path_segment(&id)))
        .await
        .map_err(|error| error.to_string())?;
    if !response.ok {
        return Err("服务端未确认删除。".into());
    }
    Ok(())
}

async fn save(
    client: ApiClient,
    id: Option<String>,
    input: CreateTaskRule,
) -> Result<Box<TaskRule>, String> {
    let expected = input.tree.clone();
    let response: TaskRuleResponse = match id {
        Some(id) => {
            client
                .patch_json(
                    &format!("/api/rules/tasks/{}", path_segment(&id)),
                    &UpdateTaskRule {
                        name: Some(input.name),
                        category_id: Some(input.category_id),
                        tree: Some(input.tree),
                        enabled: input.enabled,
                        order: None,
                    },
                )
                .await
        }
        None => client.post_json("/api/rules/tasks", &input).await,
    }
    .map_err(|error| error.to_string())?;
    if response.rule.tree != expected {
        return Err("服务端回读的任务条件树不一致。".into());
    }
    Ok(Box::new(response.rule))
}

impl RulesPage {
    pub(super) fn task_editor(&self) -> Element<'_, Message> {
        let mut content = column![].spacing(10).width(Length::Fill);
        if self.task_rules.is_empty() {
            content = content.push(
                text("还没有任务日期规则。")
                    .size(12)
                    .color(theme::tokens().text_muted),
            );
        }
        for rule in &self.task_rules {
            let category = self
                .categories
                .iter()
                .find(|row| row.id == rule.category_id)
                .map_or("未知分类", |row| row.name.as_str());
            content = content.push(
                container(
                    column![
                        row![
                            text(&rule.name).size(13),
                            text(category).size(12),
                            space::horizontal(),
                            ghost(
                                "编辑",
                                Some(Message::TaskRuleEditRequested(Box::new(rule.clone())))
                            ),
                            ghost(
                                "删除",
                                Some(Message::TaskRuleDeleteRequested(rule.id.clone()))
                            )
                        ]
                        .align_y(iced::Center)
                        .spacing(8),
                        text(format!(
                            "{} · 顺序 {} · {}",
                            if rule.enabled {
                                "已启用"
                            } else {
                                "已停用"
                            },
                            rule.order,
                            read_node(&rule.tree).summary()
                        ))
                        .size(12)
                        .color(theme::tokens().text_muted),
                    ]
                    .spacing(5),
                )
                .padding(12)
                .width(Length::Fill)
                .style(theme::sunken_style),
            );
        }
        if let Some(draft) = &self.draft {
            content = content.push(self.draft_editor(draft));
        } else {
            content = content.push(primary(
                "新建任务规则",
                (!self.busy).then_some(Message::RuleCreateRequested),
            ));
        }
        content.into()
    }

    pub(super) fn task_date_editor<'a>(
        &'a self,
        leaf: &'a DraftField,
        selected: TaskDateField,
        path: &[usize],
    ) -> Element<'a, Message> {
        let field_path = path.to_vec();
        let operator_path = path.to_vec();
        column![
            field(
                "任务日期字段",
                pick_list(
                    TaskDateField::ALL.map(DateFieldChoice),
                    Some(DateFieldChoice(selected)),
                    move |choice| node_message(&field_path, NodeAction::TaskField(choice.0))
                )
                .width(Length::Fill)
                .into()
            ),
            field(
                "操作符",
                pick_list(
                    DATE_OPERATORS
                        .iter()
                        .copied()
                        .map(OperatorChoice)
                        .collect::<Vec<_>>(),
                    Some(OperatorChoice(leaf.op)),
                    move |choice| node_message(&operator_path, NodeAction::Operator(choice.0))
                )
                .width(Length::Fill)
                .into()
            ),
            self.value_editor(leaf, path),
        ]
        .spacing(8)
        .into()
    }

    pub(super) fn open_task_rule(&mut self, rule: TaskRule) {
        self.draft = Some(RuleDraft {
            id: Some(rule.id),
            name: rule.name,
            category_id: rule.category_id,
            enabled: rule.enabled,
            tree: read_node(&rule.tree),
        });
        self.notice = None;
    }

    pub(super) fn submit_task_rule(&mut self, draft: RuleDraft) -> Task<Message> {
        let name = draft.name.trim().to_owned();
        if name.is_empty() || draft.category_id.is_empty() {
            self.notice = Some(Notice::Error("请填写规则名称并选择目标分类。".into()));
            return Task::none();
        }
        let tree = match write_node(&draft.tree, "$") {
            Ok(tree) => tree,
            Err(error) => {
                self.failed(error);
                return Task::none();
            }
        };
        let Some(client) = self.begin() else {
            return Task::none();
        };
        let input = CreateTaskRule {
            name,
            category_id: draft.category_id,
            tree,
            enabled: Some(draft.enabled),
            order: None,
        };
        Task::perform(save(client, draft.id, input), Message::TaskRuleSaved)
    }
}
