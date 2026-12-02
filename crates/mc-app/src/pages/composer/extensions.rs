use iced::{
    Element, Task,
    widget::{button, column, container, pick_list, row, space, text},
};
use mc_shared::extensions::{ComposeText, Hooks, NamedHook};

use super::{ComposerPage, Message};
use crate::{pages::extensions, theme};

#[derive(Debug, Clone)]
pub enum Action {
    Loaded(u64, Result<Hooks, String>),
    Preview(NamedHook),
    Finished(u64, Result<ComposeText, String>),
    Apply,
    Cancel,
}

#[derive(Default)]
pub(super) struct State {
    catalog: u64,
    call: u64,
    hooks: Vec<NamedHook>,
    pending: Option<(String, Option<String>, ComposeText)>,
    result: Option<ComposeText>,
    error: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct Choice(NamedHook);

impl std::fmt::Display for Choice {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0.label)
    }
}

impl ComposerPage {
    pub fn extension_hooks(&mut self) -> Task<Message> {
        self.extensions.catalog = self.extensions.catalog.wrapping_add(1);
        self.extensions.hooks.clear();
        self.clear_extension_preview();
        let epoch = self.extensions.catalog;
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        Task::perform(extensions::fetch_hooks(client), move |result| {
            Message::Extension(Action::Loaded(epoch, result))
        })
    }

    fn snapshot(&self) -> ComposeText {
        let message = self.outgoing();
        ComposeText {
            subject: message.subject,
            body_text: message.body_text,
            body_html: message.body_html,
        }
    }

    pub(super) fn clear_extension_preview(&mut self) {
        self.extensions.call = self.extensions.call.wrapping_add(1);
        self.extensions.pending = None;
        self.extensions.result = None;
        self.extensions.error = None;
    }

    fn preview_current(&self) -> bool {
        self.extensions
            .pending
            .as_ref()
            .is_some_and(|(draft, account, saved)| {
                draft == &self.draft_id && account == &self.account_id && saved == &self.snapshot()
            })
    }

    pub(super) fn update_extension(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Loaded(epoch, Ok(hooks)) if epoch == self.extensions.catalog => {
                self.extensions.hooks = hooks.transforms
            }
            Action::Preview(hook)
                if self.extensions.hooks.contains(&hook) && self.extensions.pending.is_none() =>
            {
                let Some(client) = self.client.clone() else {
                    return Task::none();
                };
                self.clear_extension_preview();
                let snapshot = self.snapshot();
                self.extensions.pending = Some((
                    self.draft_id.clone(),
                    self.account_id.clone(),
                    snapshot.clone(),
                ));
                let epoch = self.extensions.call;
                return Task::perform(
                    extensions::run_transform(client, hook, snapshot),
                    move |result| Message::Extension(Action::Finished(epoch, result)),
                );
            }
            Action::Finished(epoch, result)
                if epoch == self.extensions.call && self.preview_current() =>
            {
                match result {
                    Ok(result) => self.extensions.result = Some(result),
                    Err(error) => {
                        self.clear_extension_preview();
                        self.extensions.error = Some(error);
                    }
                }
            }
            Action::Apply if self.preview_current() => {
                if let Some(result) = self.extensions.result.take() {
                    self.subject = result.subject;
                    self.html_mode = result.body_html.is_some();
                    self.format_touched = true;
                    self.body = iced::widget::text_editor::Content::with_text(
                        result.body_html.as_deref().unwrap_or(&result.body_text),
                    );
                    self.last_body = self.body.text();
                    self.restored_body = Some((result.body_text, result.body_html));
                    self.clear_extension_preview();
                    return self.edited();
                }
            }
            Action::Cancel => self.clear_extension_preview(),
            _ => {}
        }
        Task::none()
    }

    pub(super) fn extension_panel(&self) -> Element<'_, Message> {
        if self.extensions.hooks.is_empty() && self.extensions.error.is_none() {
            return space::vertical().height(0).into();
        }
        let mut panel = column![].spacing(8);
        if self.extensions.pending.is_none() {
            panel = panel.push(
                pick_list(
                    self.extensions
                        .hooks
                        .iter()
                        .cloned()
                        .map(Choice)
                        .collect::<Vec<_>>(),
                    None::<Choice>,
                    |choice| Message::Extension(Action::Preview(choice.0)),
                )
                .placeholder("预览撰写变换"),
            );
        }
        if let Some(result) = &self.extensions.result {
            let preview: String = result.body_text.chars().take(400).collect();
            panel = panel.push(
                container(
                    column![
                        text("扩展正文预览").size(14),
                        text(&result.subject),
                        text(preview).size(13),
                        row![
                            button("应用到草稿")
                                .style(theme::primary_button)
                                .on_press(Message::Extension(Action::Apply)),
                            button("取消")
                                .style(theme::ghost_button)
                                .on_press(Message::Extension(Action::Cancel)),
                        ]
                        .spacing(8)
                    ]
                    .spacing(8),
                )
                .padding(12)
                .style(theme::sunken_style),
            );
        } else if self.extensions.pending.is_some() {
            panel = panel.push(
                row![
                    text("正在生成变换预览…").size(13),
                    button("取消")
                        .style(theme::ghost_button)
                        .on_press(Message::Extension(Action::Cancel))
                ]
                .spacing(8),
            );
        }
        if let Some(error) = &self.extensions.error {
            panel = panel.push(text(error).size(13).color(theme::TOKENS.danger));
        }
        panel.into()
    }
}
