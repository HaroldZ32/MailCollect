use iced::widget::{button, checkbox, column, container, row, scrollable, text, text_input};
use iced::{Element, Length};

use super::{AddressBook, Form, Message, Tab};
use crate::theme::{self};

fn ghost<'a>(
    caption: impl Into<String>,
    action: Option<Message>,
) -> iced::widget::Button<'a, Message> {
    button(text(caption.into()).size(13))
        .padding([6, 12])
        .style(theme::ghost_button)
        .on_press_maybe(action)
}

fn primary<'a>(caption: &'a str, action: Option<Message>) -> iced::widget::Button<'a, Message> {
    button(text(caption).size(13))
        .padding([8, 14])
        .style(theme::primary_button)
        .on_press_maybe(action)
}

impl AddressBook {
    pub fn view(&self) -> Element<'_, Message> {
        let enabled = self.client.is_some() && !self.busy;
        let available = |message| enabled.then_some(message);
        let tabs = row![
            self.tab(
                "联系人",
                Tab::Contacts,
                available(Message::Switch(Tab::Contacts))
            ),
            self.tab(
                "邮件组",
                Tab::Groups,
                available(Message::Switch(Tab::Groups))
            ),
            primary(
                match self.tab {
                    Tab::Contacts => "新建联系人",
                    Tab::Groups => "新建邮件组",
                },
                available(Message::New)
            ),
            ghost("刷新", available(Message::Reload)),
        ]
        .spacing(8)
        .align_y(iced::Center);
        let mut body = column![tabs]
            .spacing(12)
            .width(Length::Fill)
            .height(Length::Fill);
        if self.client.is_none() {
            body = body.push(
                text("离线，连接本地服务后即可读取地址簿。").color(theme::tokens().text_faint),
            );
        } else if self.busy {
            body = body.push(
                text("正在读取或保存地址簿…")
                    .size(13)
                    .color(theme::tokens().text_faint),
            );
        }
        if let Some(status) = &self.status {
            let (words, color) = match status {
                Ok(message) => (*message, theme::tokens().success),
                Err(error) => (error.as_str(), theme::tokens().danger),
            };
            body = body.push(text(words).color(color));
        }
        let list = container(
            scrollable(self.list(enabled))
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .padding(12)
        .style(theme::card_style)
        .width(Length::FillPortion(3))
        .height(Length::Fill);
        let workspace = if let Some(form) = &self.form {
            let editor = container(scrollable(self.editor(form, enabled)).height(Length::Fill))
                .padding(16)
                .style(theme::card_style)
                .width(Length::FillPortion(2))
                .height(Length::Fill);
            row![list, editor].spacing(12).height(Length::Fill)
        } else {
            row![list].height(Length::Fill)
        };
        body.push(workspace).into()
    }

    fn tab(
        &self,
        label: &'static str,
        selected: Tab,
        action: Option<Message>,
    ) -> iced::widget::Button<'_, Message> {
        let active = selected == self.tab;
        button(text(label).size(13))
            .padding([7, 12])
            .style(move |theme, status| theme::nav_item_style(active, theme, status))
            .on_press_maybe(action)
    }

    fn list(&self, enabled: bool) -> iced::widget::Column<'_, Message> {
        let mut list = column![].spacing(8).width(Length::Fill);
        match self.tab {
            Tab::Contacts if self.snapshot.contacts.is_empty() => {
                list = list.push(text("还没有联系人").color(theme::tokens().text_faint))
            }
            Tab::Groups if self.snapshot.groups.is_empty() => {
                list = list.push(text("还没有邮件组").color(theme::tokens().text_faint))
            }
            Tab::Contacts => {
                for contact in &self.snapshot.contacts {
                    list = list.push(self.entry(
                        &contact.id,
                        &contact.name,
                        contact.emails.join(" · "),
                        enabled,
                    ));
                }
            }
            Tab::Groups => {
                for group in &self.snapshot.groups {
                    list = list.push(self.entry(
                        &group.id,
                        &group.name,
                        format!("{} 位成员", group.contact_ids.len()),
                        enabled,
                    ));
                }
            }
        }
        list
    }

    fn entry<'a>(
        &self,
        id: &'a str,
        name: &'a str,
        detail: String,
        enabled: bool,
    ) -> Element<'a, Message> {
        let active = self.form.as_ref().and_then(|form| form.id.as_deref()) == Some(id);
        button(
            column![
                text(name).size(15),
                text(detail).size(13).color(theme::tokens().text_muted)
            ]
            .spacing(4)
            .width(Length::Fill),
        )
        .width(Length::Fill)
        .padding([9, 12])
        .style(move |theme, status| theme::nav_item_style(active, theme, status))
        .on_press_maybe(enabled.then(|| Message::Edit(id.to_owned())))
        .into()
    }

    fn editor<'a>(&'a self, form: &'a Form, enabled: bool) -> iced::widget::Column<'a, Message> {
        let heading = match (self.tab, form.id.is_some()) {
            (Tab::Contacts, false) => "新建联系人",
            (Tab::Contacts, true) => "编辑联系人",
            (Tab::Groups, false) => "新建邮件组",
            (Tab::Groups, true) => "编辑邮件组",
        };
        let mut editor = column![
            text(heading).size(18),
            text("名称").size(13),
            text_input("填写名称", &form.name)
                .padding([8, 10])
                .on_input_maybe(enabled.then_some(Message::Name)),
        ]
        .spacing(8)
        .width(Length::Fill);
        match self.tab {
            Tab::Contacts => {
                editor = editor.push(text("邮箱，可用逗号分隔").size(13)).push(
                    text_input("name@example.com", &form.addresses)
                        .padding([8, 10])
                        .on_input_maybe(enabled.then_some(Message::Addresses)),
                );
            }
            Tab::Groups => {
                editor = editor.push(text("成员").size(13));
                if self.snapshot.contacts.is_empty() {
                    editor = editor.push(
                        text("先创建联系人，再把联系人加入组。").color(theme::tokens().text_faint),
                    );
                }
                for contact in &self.snapshot.contacts {
                    let id = contact.id.clone();
                    let item = checkbox(form.members.contains(&id))
                        .label(format!("{} · {}", contact.name, contact.emails.join(", ")))
                        .on_toggle_maybe(
                            enabled.then_some(move |checked| Message::Member(id.clone(), checked)),
                        );
                    editor = editor.push(item);
                }
            }
        }
        let mut actions = row![primary("保存", enabled.then_some(Message::Save))].spacing(8);
        if form.id.is_some() {
            if form.confirm_delete {
                actions = actions
                    .push(ghost("确认删除", enabled.then_some(Message::Delete)))
                    .push(ghost("取消", enabled.then_some(Message::CancelDelete)));
            } else {
                actions = actions.push(ghost("删除", enabled.then_some(Message::RequestDelete)));
            }
        }
        editor.push(actions)
    }
}
