use iced::widget::{button, checkbox, column, pick_list, row, text};
use iced::{Element, Length};
use mc_shared::api::{
    MessageListItem,
    m2_mail_actions::{BulkAction, Direction, Layout, Sort},
};

use super::{Event, wrap};
use crate::pages::mail::{Mailbox, Message, ROW_HEIGHT, date_label, status};
use crate::theme::{self};

impl Mailbox {
    pub(in crate::pages::mail::views) fn bulk_toolbar(&self) -> Element<'_, Message> {
        let controls = &self.m2.controls;
        let selected = controls.selected.len();
        let ready = selected != 0 && !controls.batch_busy && self.online;
        let active = self.m2.active.is_some() && !controls.batch_busy && self.online;
        let mut toolbar = column![
            row![
                layout_button("卡片", Layout::Card, self),
                layout_button("表格", Layout::Table, self),
                sort_button("发件人", Sort::From, self),
                sort_button("主题", Sort::Subject, self),
                sort_button("日期", Sort::SentAt, self),
                button("选中可见邮件")
                    .style(theme::ghost_button)
                    .on_press_maybe(active.then(|| wrap(Event::SelectVisible))),
                button("全部标为已读")
                    .style(theme::ghost_button)
                    .on_press_maybe(active.then(|| wrap(Event::MarkAllRead))),
            ]
            .spacing(6)
            .align_y(iced::Center)
        ]
        .spacing(4);
        if selected > 0 {
            let account = controls
                .selected
                .values()
                .next()
                .filter(|first| controls.selected.values().all(|value| value == *first));
            let destinations: Vec<_> = controls
                .destinations
                .iter()
                .filter(|folder| Some(&folder.account) == account)
                .cloned()
                .collect();
            let mut actions = row![
                text(format!("已选 {selected} 封"))
                    .size(12)
                    .color(theme::tokens().text_muted),
                button("清除选择")
                    .style(theme::ghost_button)
                    .on_press(wrap(Event::Clear)),
                bulk_button("标为已读", ready, BulkAction::Read { is_read: true }),
                bulk_button("归档", ready, BulkAction::Archive),
                bulk_button("删除", ready, BulkAction::Delete { permanent: false }),
            ]
            .spacing(6)
            .align_y(iced::Center);
            if ready && !destinations.is_empty() {
                actions = actions.push(
                    pick_list(destinations, None::<super::Destination>, |destination| {
                        wrap(Event::MoveTo(destination))
                    })
                    .placeholder("移动到…"),
                );
            }
            toolbar = toolbar.push(actions);
        }
        if let Some((severity, text)) = &controls.notice {
            toolbar = toolbar.push(status(text, *severity));
        }
        toolbar.into()
    }

    pub(in crate::pages::mail::views) fn selectable_row<'a>(
        &'a self,
        item: &'a MessageListItem,
    ) -> Element<'a, Message> {
        let controls = &self.m2.controls;
        let checkbox = checkbox(controls.selected.contains_key(&item.id)).on_toggle(|checked| {
            wrap(Event::Toggle {
                id: item.id.clone(),
                account: item.account_id.clone(),
                checked,
            })
        });
        let content = match controls.prefs.layout {
            Layout::Card => self.message_row(item),
            Layout::Table => self.table_mail(item),
        };
        row![checkbox, self.star_button(item), content]
            .spacing(4)
            .align_y(iced::Center)
            .into()
    }

    pub(in crate::pages::mail::views) fn star_button<'a>(
        &'a self,
        item: &'a MessageListItem,
    ) -> Element<'a, Message> {
        let current = item.is_starred.unwrap_or(false);
        button(if current { "取消星标" } else { "星标" })
            .style(theme::ghost_button)
            .on_press_maybe(
                (self.online && !self.m2.controls.pending_stars.contains(&item.id))
                    .then(|| wrap(Event::Star(item.id.clone(), !current))),
            )
            .into()
    }

    fn table_mail<'a>(&'a self, item: &'a MessageListItem) -> Element<'a, Message> {
        let sender = item
            .from_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&item.from_email);
        let subject = if item.subject.trim().is_empty() {
            "（无主题）"
        } else {
            item.subject.as_str()
        };
        let open = button(
            row![
                text("●")
                    .size(11)
                    .color(super::super::account_color(&item.account_id)),
                text(sender)
                    .size(13)
                    .width(Length::FillPortion(2))
                    .wrapping(text::Wrapping::None),
                text(subject)
                    .size(14)
                    .width(Length::FillPortion(3))
                    .wrapping(text::Wrapping::None),
                text(date_label(&item.sent_at))
                    .size(12)
                    .color(theme::tokens().text_muted)
                    .width(Length::Fixed(100.0)),
            ]
            .spacing(6)
            .align_y(iced::Center)
            .clip(true),
        )
        .width(Length::Fill)
        .height(ROW_HEIGHT)
        .style(move |theme, state| theme::nav_item_style(!item.is_read, theme, state))
        .on_press(Message::Open(
            item.id.clone(),
            item.source == Some(mc_shared::api::MessageSource::LocalEml),
        ));
        self.message_extensions(
            item,
            row![
                open,
                button(if item.is_read {
                    "标为未读"
                } else {
                    "标为已读"
                })
                .style(theme::ghost_button)
                .on_press_maybe(
                    (!self.read_pending.contains(&item.id))
                        .then(|| Message::SetRead(item.id.clone(), !item.is_read))
                )
            ],
        )
        .spacing(4)
        .align_y(iced::Center)
        .into()
    }
}

fn layout_button(
    label: &'static str,
    layout: Layout,
    mailbox: &Mailbox,
) -> Element<'static, Message> {
    let selected = mailbox.m2.controls.prefs.layout == layout;
    button(label)
        .style(move |theme, state| theme::nav_item_style(selected, theme, state))
        .on_press_maybe(
            (!selected && !mailbox.m2.controls.preferences_busy)
                .then(|| wrap(Event::Layout(layout))),
        )
        .into()
}

fn sort_button(label: &'static str, sort: Sort, mailbox: &Mailbox) -> Element<'static, Message> {
    let preferences = mailbox.m2.controls.prefs;
    let active = preferences.sort == sort;
    let suffix = match (active, preferences.direction) {
        (true, Direction::Asc) => " ↑",
        (true, Direction::Desc) => " ↓",
        (false, _) => "",
    };
    button(text(format!("{label}{suffix}")))
        .style(move |theme, state| theme::nav_item_style(active, theme, state))
        .on_press_maybe((!mailbox.m2.controls.preferences_busy).then(|| wrap(Event::Sort(sort))))
        .into()
}

fn bulk_button(
    label: &'static str,
    enabled: bool,
    action: BulkAction,
) -> Element<'static, Message> {
    button(label)
        .style(theme::ghost_button)
        .on_press_maybe(enabled.then(|| wrap(Event::Apply(action))))
        .into()
}
