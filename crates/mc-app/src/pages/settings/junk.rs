use crate::themes::render::text;
use std::collections::BTreeSet;

use iced::{
    Element, Task,
    widget::{button, checkbox, column},
};
use mc_shared::{api::RuleListResponse, domain::Rule};
use serde::{Deserialize, Serialize};

use crate::{
    net::{ApiClient, NetError},
    theme,
};

const POLICY_PATH: &str = "/api/settings/junk-rules";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleIds {
    rule_ids: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub enum Message {
    Load,
    Loaded(Result<(Vec<Rule>, RuleIds), NetError>),
    Toggle(String, bool),
    Save,
    Saved(Result<RuleIds, NetError>),
}

#[derive(Default)]
pub(super) struct Policy {
    rules: Vec<Rule>,
    selected: BTreeSet<String>,
    saved: BTreeSet<String>,
    ready: bool,
    busy: bool,
    error: Option<String>,
}

impl Policy {
    pub(super) fn load(&mut self, client: Option<ApiClient>) -> Task<Message> {
        let Some(client) = client else {
            return Task::none();
        };
        if self.busy || self.selected != self.saved {
            return Task::none();
        }
        self.error = None;
        self.busy = true;
        Task::perform(
            async move {
                let (available, policy) = tokio::try_join!(
                    client.get_json::<RuleListResponse>("/api/rules"),
                    client.get_json(POLICY_PATH)
                )?;
                Ok((available.items, policy))
            },
            Message::Loaded,
        )
    }

    pub(super) fn update(&mut self, message: Message, client: Option<ApiClient>) -> Task<Message> {
        match message {
            Message::Load => return self.load(client),
            Message::Loaded(result) => {
                self.busy = false;
                match result {
                    Ok((rules, policy)) => {
                        self.ready = true;
                        self.rules = rules;
                        self.selected = policy.rule_ids;
                        self.saved.clone_from(&self.selected);
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Message::Toggle(id, value) if self.ready && !self.busy => {
                if value {
                    self.selected.insert(id);
                } else {
                    self.selected.remove(&id);
                }
            }
            Message::Save if self.ready && !self.busy => {
                let Some(client) = client else {
                    return Task::none();
                };
                self.busy = true;
                self.error = None;
                let input = RuleIds {
                    rule_ids: self.selected.clone(),
                };
                return Task::perform(
                    async move { client.put_json(POLICY_PATH, &input).await },
                    Message::Saved,
                );
            }
            Message::Saved(result) => {
                self.busy = false;
                match result {
                    Ok(policy) => {
                        self.saved = policy.rule_ids;
                        self.selected.clone_from(&self.saved);
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            _ => {}
        }
        Task::none()
    }

    pub(super) fn view(&self) -> Element<'_, Message> {
        let mut panel = column![
            text("自动标记垃圾邮件").size(theme::text_size(14.0)),
            text("只对新收到且命中所选邮件规则的邮件生效。阻止或解除阻止发件人可在阅读页操作。")
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted)
        ]
        .spacing(8);
        if let Some(error) = &self.error {
            panel = panel.push(
                text(error)
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().danger),
            );
        }
        if !self.ready {
            return panel
                .push(
                    button(if self.busy {
                        "正在读取…"
                    } else {
                        "读取垃圾邮件规则"
                    })
                    .style(theme::ghost_button)
                    .on_press_maybe((!self.busy).then_some(Message::Load)),
                )
                .into();
        }
        if self.rules.is_empty() {
            panel = panel.push(text("尚无邮件规则，可在规则页创建。"));
        }
        for rule in &self.rules {
            let picked = self.selected.contains(&rule.id);
            let field = checkbox(picked).label(&rule.name);
            panel = panel.push(if self.busy {
                field
            } else {
                field.on_toggle(|value| Message::Toggle(rule.id.clone(), value))
            });
        }
        panel
            .push(
                button("保存垃圾邮件规则")
                    .style(theme::primary_button)
                    .on_press_maybe(
                        (!self.busy && self.selected != self.saved).then_some(Message::Save),
                    ),
            )
            .into()
    }
}
