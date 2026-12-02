use iced::widget::{button, checkbox, column, row, text_input};
use iced::{Element, Length, Task};
use mc_shared::api::m2_mail_actions::{PreferencesPatch, ViewFilters};

use super::Action;
use crate::pages::mail::{Mailbox, Message};
use crate::theme;

#[derive(Debug, Clone, Copy)]
pub enum Field {
    From,
    To,
    Subject,
    Body,
}

#[derive(Debug, Clone, Copy)]
pub enum Switch {
    Unread,
    Starred,
    Contact,
    Tagged,
    Attachment,
}

#[derive(Debug, Clone)]
pub enum Event {
    Input(Field, String),
    Toggle(Switch, bool),
    Apply,
    Clear,
    Pin(bool),
}

#[derive(Default)]
pub(super) struct Quick {
    pub(super) applied: ViewFilters,
    fields: [String; 4],
    pub(super) pin_intent: Option<bool>,
}

impl Field {
    const fn index(self) -> usize {
        match self {
            Self::From => 0,
            Self::To => 1,
            Self::Subject => 2,
            Self::Body => 3,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::From => "发件人筛选",
            Self::To => "收件人或抄送",
            Self::Subject => "主题筛选",
            Self::Body => "正文筛选",
        }
    }
}

impl Quick {
    pub(super) fn restore(&mut self, value: ViewFilters) {
        self.fields = [&value.from, &value.to, &value.subject, &value.body]
            .map(|value| value.clone().unwrap_or_default());
        self.applied = value;
    }

    fn apply_text(&mut self) {
        let [from, to, subject, body] = self.fields.each_ref().map(|value| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        });
        self.applied.from = from;
        self.applied.to = to;
        self.applied.subject = subject;
        self.applied.body = body;
    }
}

fn wrap(event: Event) -> Message {
    Message::Views(Action::Quick(event))
}

impl Mailbox {
    pub(super) fn update_quick(&mut self, event: Event) -> Task<Message> {
        let quick = &mut self.m2.quick;
        match event {
            Event::Input(field, value) => {
                quick.fields[field.index()] = value;
                return Task::none();
            }
            Event::Toggle(switch, enabled) => match switch {
                Switch::Unread => self.filters.unread_only = enabled.then_some(true),
                Switch::Starred => quick.applied.starred_only = enabled,
                Switch::Contact => quick.applied.contact_only = enabled,
                Switch::Tagged => quick.applied.tagged_only = enabled,
                Switch::Attachment => quick.applied.has_attachments = enabled,
            },
            Event::Apply => quick.apply_text(),
            Event::Clear => {
                *quick = Quick {
                    pin_intent: quick.pin_intent,
                    ..Quick::default()
                };
                self.filters.unread_only = None;
            }
            Event::Pin(enabled) => {
                quick.pin_intent = Some(enabled);
                if enabled {
                    quick.apply_text();
                }
                let save = self.save_quick_pin(enabled);
                return Task::batch([self.reload_page(), save]);
            }
        }
        Task::batch([self.reload_page(), self.persist_pin_if_active()])
    }

    pub(super) fn persist_pin_if_active(&mut self) -> Task<Message> {
        if self.quick_is_pinned() {
            return self.save_quick_pin(true);
        }
        Task::none()
    }

    pub(super) fn quick_is_pinned(&self) -> bool {
        self.m2
            .quick
            .pin_intent
            .unwrap_or(self.m2.controls.prefs.filter_pinned)
    }

    fn save_quick_pin(&mut self, pinned: bool) -> Task<Message> {
        let mut filters = self.m2.quick.applied.clone();
        filters.unread_only = self.filters.unread_only == Some(true);
        self.save_preferences(PreferencesPatch {
            filter_pinned: Some(pinned),
            pinned_filters: pinned.then_some(filters),
            ..PreferencesPatch::default()
        })
    }

    pub(super) fn quick_toolbar(&self) -> Element<'_, Message> {
        let applied = &self.m2.quick.applied;
        let input = |field: Field| {
            text_input(field.label(), &self.m2.quick.fields[field.index()])
                .on_input(move |value| wrap(Event::Input(field, value)))
                .on_submit(wrap(Event::Apply))
                .width(Length::Fill)
        };
        let toggle = |label, value, switch| {
            checkbox(value)
                .label(label)
                .on_toggle(move |value| wrap(Event::Toggle(switch, value)))
        };
        column![
            row![
                checkbox(self.quick_is_pinned())
                    .label("固定快筛")
                    .on_toggle_maybe(
                        (!self.m2.controls.preferences_busy)
                            .then_some(|value| wrap(Event::Pin(value)))
                    ),
                toggle(
                    "快筛未读",
                    self.filters.unread_only == Some(true),
                    Switch::Unread
                ),
                toggle("仅星标", applied.starred_only, Switch::Starred),
                toggle("仅联系人", applied.contact_only, Switch::Contact),
                toggle("有标签", applied.tagged_only, Switch::Tagged),
                toggle("有附件", applied.has_attachments, Switch::Attachment),
                button("清除快筛")
                    .style(theme::ghost_button)
                    .on_press(wrap(Event::Clear)),
            ]
            .spacing(9)
            .align_y(iced::Center),
            row![
                input(Field::From),
                input(Field::To),
                input(Field::Subject),
                input(Field::Body),
                button("应用快筛")
                    .style(theme::ghost_button)
                    .on_press(wrap(Event::Apply)),
            ]
            .spacing(6)
            .align_y(iced::Center),
        ]
        .spacing(5)
        .into()
    }
}
