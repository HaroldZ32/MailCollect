use crate::themes::render::text;
use iced::widget::{button, checkbox, column, container, pick_list, row, scrollable};
use iced::{Color, Element, Length};
use mc_shared::api::m2_views::{ViewKind, ViewMode, ViewRow};

use super::{Action, Choice, Mode};
use crate::pages::mail::{Mailbox, Message, ROW_HEIGHT, status};
use crate::theme::{self, Severity};

impl Mailbox {
    pub(in crate::pages::mail) fn views_sidebar(&self) -> Element<'_, Message> {
        let modes = [
            ViewMode::All,
            ViewMode::Unified,
            ViewMode::Unread,
            ViewMode::Favorite,
            ViewMode::Recent,
        ]
        .map(Mode);
        let mut panel = column![
            pick_list(modes, Some(self.m2.mode), |mode| Message::Views(
                Action::Mode(mode)
            ))
            .width(Length::Fill)
        ]
        .spacing(3);
        for item in &self.m2.folders {
            let selected = self
                .m2
                .active
                .as_ref()
                .is_some_and(|active| active.id == item.id);
            let mut contents = row![].spacing(6);
            if item.kind == ViewKind::Folder
                && let Some(source) = item.folders.first()
            {
                contents = contents.push(
                    text("●")
                        .size(theme::text_size(11.0))
                        .color(account_color(&source.account_id)),
                );
            }
            contents = contents.push(
                text(&item.label)
                    .size(theme::text_size(13.0))
                    .width(Length::Fill),
            );
            if item.unread > 0 {
                contents = contents.push(
                    text(item.unread)
                        .size(theme::text_size(12.0))
                        .color(theme::tokens().accent),
                );
            }
            panel = panel.push(
                button(contents)
                    .width(Length::Fill)
                    .style(move |theme, status| theme::nav_item_style(selected, theme, status))
                    .on_press(Message::Views(Action::Select(item.id.clone()))),
            );
        }
        if let Some(error) = self.m2.catalog_error.as_deref() {
            panel = panel.push(status(error, Severity::Warning));
        } else if self.m2.folders.is_empty() {
            panel = panel.push(
                text("此视图暂无文件夹")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_muted),
            );
        }
        panel.into()
    }

    pub(in crate::pages::mail) fn view_inbox(&self) -> Element<'_, Message> {
        let mut body = column![
            row![
                pick_list(
                    [Choice::Folder, Choice::Grouped, Choice::Flat],
                    Some(self.m2.threaded),
                    |choice| Message::Views(Action::Threaded(choice))
                ),
                checkbox(self.m2.include_ignored)
                    .label("显示忽略会话")
                    .on_toggle(|show| Message::Views(Action::ShowIgnored(show))),
            ]
            .spacing(12)
            .align_y(iced::Center)
        ]
        .spacing(6)
        .height(Length::Fill)
        .push(self.quick_toolbar())
        .push(self.bulk_toolbar());
        let mut rows = column![].spacing(3).width(Length::Fill);
        for item in &self.m2.rows {
            rows = match item {
                ViewRow::Message { message } => rows.push(self.selectable_row(message)),
                ViewRow::Thread {
                    id,
                    account_id,
                    latest,
                    message_count,
                    unread,
                    ignored,
                } => {
                    let open = self.m2.expanded.get(id);
                    let expand = button(if open.is_some() {
                        "折叠会话"
                    } else {
                        "展开会话"
                    })
                    .style(theme::ghost_button)
                    .on_press(Message::Views(Action::Toggle(id.clone())));
                    let ignore = button(if *ignored {
                        "取消忽略"
                    } else {
                        "忽略会话"
                    })
                    .style(theme::ghost_button)
                    .on_press_maybe(
                        (!self.m2.pending_ignores.contains(id))
                            .then(|| Message::Views(Action::Ignore(id.clone(), !ignored))),
                    );
                    let subject = if latest.subject.trim().is_empty() {
                        "（无主题）"
                    } else {
                        latest.subject.as_str()
                    };
                    let mut heading = row![
                        text("●")
                            .size(theme::text_size(11.0))
                            .color(account_color(account_id)),
                        text(subject)
                            .size(theme::text_size(14.0))
                            .width(Length::Fill)
                            .wrapping(iced::widget::text::Wrapping::None),
                        text(format!("{message_count} 封 · {unread} 未读"))
                            .size(theme::text_size(12.0))
                            .color(theme::tokens().text_muted),
                        self.star_button(latest),
                        expand,
                        ignore
                    ]
                    .spacing(6)
                    .align_y(iced::Center)
                    .height(ROW_HEIGHT);
                    if self.extensions_has_cells(&latest.id) {
                        heading = heading.push(self.extension_cells(&latest.id));
                    }
                    let mut rows = rows.push(
                        container(heading)
                            .padding([0, 8])
                            .style(theme::sunken_style),
                    );
                    if let Some(members) = open {
                        match members {
                            Some(detail) => {
                                for message in &detail.items {
                                    rows =
                                        rows.push(container(self.selectable_row(message)).padding(
                                            iced::Padding {
                                                left: 18.0,
                                                ..iced::Padding::default()
                                            },
                                        ));
                                }
                            }
                            None => {
                                rows =
                                    rows.push(text("正在加载会话…").size(theme::text_size(12.0)));
                            }
                        }
                    }
                    rows
                }
            };
        }
        if self.m2.rows.is_empty() {
            rows = rows.push(
                text(if self.m2.loading {
                    "正在加载邮件…"
                } else {
                    "此视图没有邮件"
                })
                .size(theme::text_size(14.0))
                .color(theme::tokens().text_muted),
            );
        }
        body = body.push(scrollable(rows).height(Length::Fill));
        if let Some(error) = self.m2.error.as_deref() {
            body = body.push(status(error, Severity::Danger));
        }
        if self.m2.cursor.is_some() {
            body = body.push(
                button("加载更多")
                    .style(theme::ghost_button)
                    .on_press_maybe((!self.m2.loading).then_some(Message::Views(Action::More))),
            );
        }
        body.into()
    }
}

pub(in crate::pages::mail) fn account_color(account: &str) -> Color {
    let hash = account.bytes().fold(2_166_136_261u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    });
    let colors = [
        theme::TOKENS.accent,
        theme::TOKENS.iris,
        theme::TOKENS.success,
        theme::TOKENS.warning,
        theme::TOKENS.danger,
    ];
    colors
        .get((hash % 5) as usize)
        .copied()
        .unwrap_or(theme::TOKENS.accent)
}
