use std::collections::BTreeMap;

use iced::{
    Element, Task,
    widget::{button, column, pick_list, row, space, text},
};
use mc_shared::extensions::{
    ColumnResults, CommandHook, CommandResult, Hooks, MAX_COLUMN_ROWS, NamedHook, Placement,
};

use super::{Mailbox, Message};
use crate::{pages::extensions, theme};

#[derive(Debug, Clone)]
pub enum Action {
    Loaded(u64, Result<Hooks, String>),
    Run(CommandHook),
    Command(u64, Result<CommandResult, String>),
    Cells(u64, NamedHook, Result<ColumnResults, String>),
}

#[derive(Default)]
pub(super) struct State {
    epoch: u64,
    batch: u64,
    hooks: Hooks,
    values: BTreeMap<String, Vec<(String, String)>>,
    load: Option<iced::task::Handle>,
    feedback: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct CommandChoice(CommandHook);

impl std::fmt::Display for CommandChoice {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0.label)
    }
}

impl Mailbox {
    pub fn extension_hooks(&mut self) -> Task<Message> {
        self.extensions.epoch = self.extensions.epoch.wrapping_add(1);
        self.extensions.hooks = Hooks::default();
        self.extensions.values.clear();
        let epoch = self.extensions.epoch;
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        Task::perform(extensions::fetch_hooks(client), move |result| {
            Message::Extension(Action::Loaded(epoch, result))
        })
    }

    pub(super) fn update_extension(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Loaded(epoch, Ok(hooks)) if epoch == self.extensions.epoch => {
                self.extensions.hooks = hooks;
                self.refresh_extension_columns()
            }
            Action::Run(hook) if self.extensions.hooks.commands.contains(&hook) => {
                let Some(client) = self.client.clone() else {
                    return Task::none();
                };
                let epoch = self.extensions.epoch;
                Task::perform(extensions::run_command(client, hook), move |result| {
                    Message::Extension(Action::Command(epoch, result))
                })
            }
            Action::Command(epoch, result) if epoch == self.extensions.epoch => {
                self.extensions.feedback = match result {
                    Ok(result) => result.notice,
                    Err(error) => Some(error),
                };
                Task::none()
            }
            Action::Cells(batch, hook, Ok(result))
                if batch == self.extensions.batch
                    && self.extensions.hooks.columns.contains(&hook) =>
            {
                for cell in result.items {
                    if let Some(value) = cell.text {
                        self.extensions
                            .values
                            .entry(cell.message_id)
                            .or_default()
                            .push((hook.label.clone(), value));
                    }
                }
                Task::none()
            }
            _ => Task::none(),
        }
    }

    pub(super) fn refresh_extension_columns(&mut self) -> Task<Message> {
        self.extensions.batch = self.extensions.batch.wrapping_add(1);
        self.extensions.values.clear();
        if let Some(previous) = self.extensions.load.take() {
            previous.abort();
        }
        let batch = self.extensions.batch;
        let Some(client) = self
            .client
            .clone()
            .filter(|_| !self.extensions.hooks.columns.is_empty())
        else {
            return Task::none();
        };
        let ids: Vec<_> = if self.show_views() {
            self.extension_view_ids()
        } else {
            self.rows
                .iter()
                .take(MAX_COLUMN_ROWS)
                .map(|row| row.id.clone())
                .collect()
        };
        if ids.is_empty() {
            return Task::none();
        }
        // Keep each request within the ABI cap, even for expanded threads.
        let hooks = self.extensions.hooks.columns.clone();
        let (task, handle) = Task::perform(
            async move {
                let mut complete = Vec::new();
                for hook in hooks {
                    for chunk in ids.chunks(MAX_COLUMN_ROWS) {
                        let result =
                            extensions::render_column(client.clone(), hook.clone(), chunk.to_vec())
                                .await;
                        complete.push((hook.clone(), result));
                    }
                }
                complete
            },
            move |results| results,
        )
        .then(move |results| {
            Task::batch(results.into_iter().map(|(hook, result)| {
                Task::done(Message::Extension(Action::Cells(batch, hook, result)))
            }))
        })
        .abortable();
        self.extensions.load = Some(handle.abort_on_drop());
        task
    }

    pub(super) fn extension_toolbar(&self) -> Element<'_, Message> {
        if self.extensions.hooks.commands.is_empty() && self.extensions.feedback.is_none() {
            return space::vertical().height(0).into();
        }
        let mut controls = row![].spacing(8).align_y(iced::Center);
        let mut commands = Vec::new();
        for hook in &self.extensions.hooks.commands {
            match hook.placement {
                Placement::Toolbar => {
                    controls = controls.push(
                        button(text(&hook.label).size(12))
                            .style(theme::ghost_button)
                            .on_press(Message::Extension(Action::Run(hook.clone()))),
                    )
                }
                Placement::Command => commands.push(CommandChoice(hook.clone())),
            }
        }
        if !commands.is_empty() {
            controls = controls.push(
                pick_list(commands, None::<CommandChoice>, |choice| {
                    Message::Extension(Action::Run(choice.0))
                })
                .placeholder("扩展命令"),
            );
        }
        let mut panel = column![controls].spacing(4);
        if let Some(feedback) = &self.extensions.feedback {
            panel = panel.push(text(feedback).size(12));
        }
        panel.into()
    }

    pub(super) fn extensions_has_cells(&self, id: &str) -> bool {
        self.extensions.values.contains_key(id)
    }

    pub(super) fn extension_cells(&self, id: &str) -> Element<'_, Message> {
        let Some(values) = self.extensions.values.get(id) else {
            return space::vertical().height(0).into();
        };
        row(values.iter().map(|(label, value)| {
            text(format!("{label}：{value}"))
                .size(11)
                .color(theme::TOKENS.text_muted)
                .into()
        }))
        .spacing(8)
        .into()
    }
}
