use crate::themes::render::{text, text_input};
use std::collections::HashSet;

use iced::widget::{button, column, container};
use iced::{Element, Length, Task};
use mc_shared::contacts::{List, Suggestion, email_key};

use super::{ComposerPage, Message, field, split_recipients};
use crate::net::{ApiClient, path_segment};
use crate::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecipientField {
    To,
    Cc,
    Bcc,
}

#[derive(Default)]
pub(super) struct Suggestions {
    pub(super) generation: u64,
    active: Option<RecipientField>,
    matches: Vec<Suggestion>,
    unavailable: bool,
}

impl Suggestions {
    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.active = None;
        self.matches.clear();
        self.unavailable = false;
    }

    fn request(
        &mut self,
        field: RecipientField,
        value: &str,
        client: Option<ApiClient>,
    ) -> Task<Message> {
        self.clear();
        let Some(client) = client else {
            return Task::none();
        };
        let (_, token) = recipient_token(value);
        if token.is_empty() {
            return Task::none();
        }
        self.active = Some(field);
        let generation = self.generation;
        let path = format!(
            "/api/contacts/autocomplete?q={}&limit=6",
            path_segment(&token)
        );
        Task::perform(
            async move {
                client
                    .get_json::<List<Suggestion>>(&path)
                    .await
                    .map(|list| list.items)
                    .map_err(|_| ())
            },
            move |result| Message::RecipientSuggestions(generation, result),
        )
    }

    pub(super) fn complete(&mut self, generation: u64, result: Result<Vec<Suggestion>, ()>) {
        if generation == self.generation {
            match result {
                Ok(matches) => self.matches = matches,
                Err(()) => self.unavailable = true,
            }
        }
    }
}

impl ComposerPage {
    pub(super) fn change_recipient(
        &mut self,
        field: RecipientField,
        value: String,
    ) -> Task<Message> {
        let lookup = self
            .recipient_suggestions
            .request(field, &value, self.client.clone());
        self.set_recipient(field, value);
        Task::batch([self.edited(), lookup])
    }

    fn set_recipient(&mut self, field: RecipientField, value: String) {
        match field {
            RecipientField::To => {
                self.to = value;
                self.auto_to = false;
            }
            RecipientField::Cc => self.cc = value,
            RecipientField::Bcc => self.bcc = value,
        }
    }

    pub(super) fn insert_suggestion(&mut self, generation: u64, index: usize) -> Task<Message> {
        if self.recipient_suggestions.generation != generation {
            return Task::none();
        }
        let Some(field) = self.recipient_suggestions.active else {
            return Task::none();
        };
        let Some(suggestion) = self.recipient_suggestions.matches.get(index) else {
            return Task::none();
        };
        let addresses = match suggestion {
            Suggestion::Contact { email, .. } => std::slice::from_ref(email),
            Suggestion::Group { emails, .. } => emails.as_slice(),
        };
        if addresses.is_empty() {
            return Task::none();
        }
        let raw = match field {
            RecipientField::To => &self.to,
            RecipientField::Cc => &self.cc,
            RecipientField::Bcc => &self.bcc,
        };
        let next = insert_addresses(raw, addresses);
        self.recipient_suggestions.clear();
        self.set_recipient(field, next);
        self.edited()
    }

    pub(super) fn recipient_field<'a>(
        &self,
        kind: RecipientField,
        label: &'static str,
        placeholder: &'static str,
        value: &'a str,
    ) -> Element<'a, Message> {
        let on_input = match kind {
            RecipientField::To => Message::ToChanged,
            RecipientField::Cc => Message::CcChanged,
            RecipientField::Bcc => Message::BccChanged,
        };
        let input = field(
            label,
            text_input(placeholder, value)
                .padding([9, 12])
                .width(Length::Fill)
                .on_input(on_input)
                .into(),
        );
        let contents = column![input].spacing(4);
        if self.recipient_suggestions.active != Some(kind) {
            return contents.into();
        }
        if self.recipient_suggestions.unavailable {
            return contents
                .push(
                    text("暂时无法补全，可手动输入地址。")
                        .size(theme::text_size(13.0))
                        .color(theme::tokens().text_muted),
                )
                .into();
        }
        if self.recipient_suggestions.matches.is_empty() {
            return contents.into();
        }
        let mut choices = column![].spacing(2).width(Length::Fill);
        for (index, item) in self.recipient_suggestions.matches.iter().enumerate() {
            let (label, enabled) = match item {
                Suggestion::Contact { name, email, .. } => (format!("{name} · {email}"), true),
                Suggestion::Group { name, emails, .. } => (
                    format!("{name} · 邮件组 · {} 个地址", emails.len()),
                    !emails.is_empty(),
                ),
            };
            let message =
                Message::RecipientSuggestionPicked(self.recipient_suggestions.generation, index);
            choices = choices.push(
                button(text(label).size(theme::text_size(13.0)))
                    .padding([6, 10])
                    .width(Length::Fill)
                    .style(theme::ghost_button)
                    .on_press_maybe(enabled.then_some(message)),
            );
        }
        contents
            .push(container(choices).padding(4).style(theme::card_style))
            .into()
    }
}

fn recipient_token(raw: &str) -> (Vec<String>, String) {
    let mut addresses = split_recipients(raw);
    let token = if raw.trim_end().ends_with([',', ';', '\n', '\r']) || raw.ends_with(['\n', '\r']) {
        String::new()
    } else {
        addresses.pop().unwrap_or_default()
    };
    (addresses, token)
}

fn insert_addresses(raw: &str, selected: &[String]) -> String {
    let (typed, _) = recipient_token(raw);
    let mut seen = HashSet::new();
    typed
        .into_iter()
        .chain(selected.iter().cloned())
        .filter(|part| {
            let address = part
                .strip_suffix('>')
                .and_then(|part| part.rsplit_once('<').map(|(_, address)| address))
                .unwrap_or(part);
            seen.insert(email_key(address))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_search_token_and_deduplicates_display_and_group_addresses() {
        let output = insert_addresses(
            "\"Doe, J\" <A@example.test>, 研究组",
            &[
                "a@EXAMPLE.test".into(),
                "b@example.test".into(),
                "B@example.test".into(),
            ],
        );
        assert_eq!(output, "\"Doe, J\" <A@example.test>, b@example.test");
        assert_eq!(
            recipient_token("a@x.test,  "),
            (vec!["a@x.test".into()], String::new())
        );
    }

    #[test]
    fn late_lookup_cannot_fill_a_new_request() {
        let mut state = Suggestions::default();
        let generation = state.generation;
        state.clear();
        state.complete(generation, Err(()));
        assert!(!state.unavailable);
    }
}
