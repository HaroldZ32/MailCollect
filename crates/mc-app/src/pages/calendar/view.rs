use iced::widget::{button, column, container, row, scrollable, text, text_input};
use iced::{Element, Length};
use jiff::{
    ToSpan, ZonedDateTime,
    civil::{Date, Time},
};
use mc_shared::calendar::{CalendarOccurrence, Kind, time};

use super::{Calendar, Message, Mode};
use crate::theme;

impl Calendar {
    pub fn view(&self) -> Element<'_, Message> {
        let mut modes = row![].spacing(4);
        for (mode, label) in [
            (Mode::Month, "月"),
            (Mode::Week, "周"),
            (Mode::Agenda, "议程"),
        ] {
            let selected = self.mode == mode;
            modes = modes.push(
                button(label)
                    .style(move |theme, status| theme::nav_item_style(selected, theme, status))
                    .on_press(Message::Mode(mode)),
            );
        }
        let enabled = self.client.is_some() && !self.busy;
        let (first, last) = self.days();
        let title = if self.mode == Mode::Month {
            self.day.strftime("%Y年%m月").to_string()
        } else {
            format!("{} 至 {}", first, last.saturating_sub(1.day()))
        };
        let mut panel = column![
            row![
                button("上一段")
                    .style(theme::ghost_button)
                    .on_press(Message::Move(-1)),
                button("今天")
                    .style(theme::ghost_button)
                    .on_press(Message::Today),
                button("下一段")
                    .style(theme::ghost_button)
                    .on_press(Message::Move(1)),
                text(title).size(20).width(Length::Fill),
                modes
            ]
            .spacing(8)
            .align_y(iced::Center),
            row![
                text("显示时区").size(13),
                text_input("IANA 时区", &self.zone_input)
                    .on_input(Message::Timezone)
                    .width(Length::Fixed(175.0)),
                iced::widget::space::horizontal(),
                button("打印日历")
                    .style(theme::ghost_button)
                    .on_press_maybe(
                        (enabled && self.print_document().is_some()).then_some(Message::Print)
                    ),
                button("新建事件")
                    .style(theme::primary_button)
                    .on_press_maybe(enabled.then_some(Message::New(Kind::Event))),
                button("新建任务")
                    .style(theme::ghost_button)
                    .on_press_maybe(enabled.then_some(Message::New(Kind::Task)))
            ]
            .spacing(8)
            .align_y(iced::Center),
        ]
        .spacing(10);
        if let Some(error) = &self.error {
            panel = panel.push(text(error).size(13));
        }
        if let Some(notice) = &self.notice {
            panel = panel.push(text(notice).size(13).color(theme::TOKENS.text_muted));
        }
        if self.loading {
            panel = panel.push(text("读取日历…").size(13).color(theme::TOKENS.text_muted));
        }
        if let Some(editor) = &self.editor {
            panel = panel.push(
                container(editor.view(self.busy))
                    .padding(12)
                    .style(theme::card_style)
                    .width(Length::Fill),
            );
        }
        panel = panel.push(match self.mode {
            Mode::Agenda => self.agenda(),
            Mode::Month | Mode::Week => self.grid(first, last),
        });
        panel = panel.push(
            row![
                text_input("本地 .ics 文件路径", &self.file).on_input(Message::File),
                button("导入 ICS")
                    .style(theme::ghost_button)
                    .on_press_maybe(enabled.then_some(Message::Import)),
                button("导出 ICS")
                    .style(theme::ghost_button)
                    .on_press_maybe(enabled.then_some(Message::Export))
            ]
            .spacing(8),
        );
        scrollable(container(panel).padding(12).width(Length::Fill))
            .height(Length::Fill)
            .into()
    }

    fn grid(&self, first: Date, last: Date) -> Element<'_, Message> {
        let headers = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
        let mut labels = row![].spacing(3);
        for label in headers {
            labels = labels.push(
                container(text(label).size(12).color(theme::TOKENS.text_muted))
                    .padding(5)
                    .width(Length::Fill),
            );
        }
        let mut grid = column![labels].spacing(3);
        let mut cursor = first;
        while cursor < last {
            let mut week = row![].spacing(3);
            for _ in 0..7 {
                let other = self.mode == Mode::Month && cursor.month() != self.day.month();
                let day_number = text(cursor.day().to_string()).size(12).color(if other {
                    theme::TOKENS.text_muted
                } else {
                    theme::TOKENS.text
                });
                let mut entries = column![].spacing(2);
                for item in self.items.iter().filter(|item| self.overlaps(item, cursor)) {
                    let event = &item.item.calendar;
                    let title = if self.mode == Mode::Week && !event.time.all_day {
                        self.zoned(&item.start_at).map_or_else(
                            || event.title.clone(),
                            |when| format!("{} {}", when.strftime("%H:%M"), event.title),
                        )
                    } else {
                        event.title.clone()
                    };
                    entries = entries.push(
                        button(text(title).size(12))
                            .style(theme::ghost_button)
                            .on_press(Message::Edit(item.item.id.clone()))
                            .width(Length::Fill),
                    );
                }
                let height = if self.mode == Mode::Week { 330.0 } else { 82.0 };
                let cell = column![day_number, scrollable(entries).height(Length::Fill)].spacing(4);
                week = week.push(
                    container(cell)
                        .padding(7)
                        .height(Length::Fixed(height))
                        .width(Length::Fill)
                        .style(theme::card_style),
                );
                let Ok(next) = cursor.tomorrow() else {
                    break;
                };
                cursor = next;
            }
            grid = grid.push(week);
        }
        grid.into()
    }

    fn agenda(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(5);
        if self.items.is_empty() && !self.loading {
            return text("此范围没有事件或任务").size(14).into();
        }
        for occurrence in &self.items {
            let event = &occurrence.item.calendar;
            let starts = self.zoned(&occurrence.start_at);
            let label = if event.time.all_day {
                starts.map_or_else(
                    || event.time.start.clone(),
                    |stamp| stamp.strftime("%m-%d 全天").to_string(),
                )
            } else {
                starts.map_or_else(
                    || occurrence.start_at.clone(),
                    |stamp| stamp.strftime("%m-%d %H:%M").to_string(),
                )
            };
            let kind = match (event.kind, event.completed) {
                (Kind::Task, Some(true)) => "已完成",
                (Kind::Task, _) => "任务",
                (Kind::Event, _) => "事件",
            };
            let detail = event.location.as_deref().unwrap_or("");
            list = list.push(
                button(
                    row![
                        text(label).size(13).width(Length::Fixed(128.0)),
                        text(kind).size(12).width(Length::Fixed(58.0)),
                        text(&event.title).width(Length::Fill),
                        text(detail).size(12)
                    ]
                    .spacing(8),
                )
                .style(theme::ghost_button)
                .width(Length::Fill)
                .on_press(Message::Edit(occurrence.item.id.clone())),
            );
        }
        list.into()
    }

    fn zoned(&self, value: &str) -> Option<ZonedDateTime> {
        let stamp = time::absolute(value).ok()?;
        let zone = time::timezone(&self.zone).ok()?;
        Some(stamp.to_zoned_datetime(zone))
    }

    fn overlaps(&self, item: &CalendarOccurrence, day: Date) -> bool {
        let Some(start) = self.zoned(&item.start_at) else {
            return false;
        };
        let Some(end) = self.zoned(&item.end_at) else {
            return false;
        };
        let Ok(next) = day.tomorrow() else {
            return false;
        };
        let a = day.to_datetime(Time::midnight());
        let b = next.to_datetime(Time::midnight());
        start.datetime() < b && end.datetime() > a
    }
}
