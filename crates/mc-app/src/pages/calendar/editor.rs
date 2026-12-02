use iced::widget::{button, checkbox, column, row, text, text_input};
use iced::{Element, Length};
use jiff::{
    ToSpan,
    civil::{Date, DateTime},
};
use mc_shared::calendar::{CalendarInput, CalendarItem, CalendarTime, Kind, Repeat, time};

use super::Message;
use crate::theme;

#[derive(Debug, Clone, Copy)]
pub enum Field {
    Title,
    Description,
    Location,
    Start,
    End,
    Zone,
    Repeat,
    Reminders,
}

pub(super) struct Editor {
    pub(super) id: Option<String>,
    pub(super) completed: bool,
    pub(super) confirm: bool,
    kind: Kind,
    all_day: bool,
    fields: [String; 8],
}

impl Field {
    const fn index(self) -> usize {
        match self {
            Self::Title => 0,
            Self::Description => 1,
            Self::Location => 2,
            Self::Start => 3,
            Self::End => 4,
            Self::Zone => 5,
            Self::Repeat => 6,
            Self::Reminders => 7,
        }
    }
}

impl Editor {
    pub(super) fn new(kind: Kind, day: Date, zone: &str) -> Self {
        Self {
            id: None,
            completed: false,
            confirm: false,
            kind,
            all_day: false,
            fields: [
                String::new(),
                String::new(),
                String::new(),
                format!("{day}T09:00"),
                format!("{day}T10:00"),
                zone.to_owned(),
                String::new(),
                String::new(),
            ],
        }
    }

    pub(super) fn from(item: CalendarItem) -> Self {
        let value = item.calendar;
        let display = |stamp: String| {
            if value.time.all_day {
                return stamp;
            }
            time::absolute(&stamp)
                .ok()
                .zip(time::timezone(&value.time.timezone).ok())
                .map_or(stamp, |(stamp, zone)| super::zoned_text(stamp, &zone))
        };
        let repeat = value
            .recurrence
            .as_ref()
            .map_or_else(String::new, format_repeat);
        Self {
            id: Some(item.id),
            completed: value.completed.unwrap_or(false),
            confirm: false,
            kind: value.kind,
            all_day: value.time.all_day,
            fields: [
                value.title,
                value.description.unwrap_or_default(),
                value.location.unwrap_or_default(),
                display(value.time.start),
                display(value.time.end),
                value.time.timezone,
                repeat,
                value
                    .reminder_minutes
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ],
        }
    }

    pub(super) fn set(&mut self, field: Field, value: String) {
        self.fields[field.index()] = value;
    }

    pub(super) fn all_day(&mut self, value: bool) {
        if self.all_day == value {
            return;
        }
        self.all_day = value;
        let start = self.fields[3]
            .split('T')
            .next()
            .and_then(|stamp| time::date(stamp).ok());
        let end = self.fields[4]
            .split('T')
            .next()
            .and_then(|stamp| time::date(stamp).ok());
        if let (Some(start), Some(end)) = (start, end) {
            if value {
                self.fields[3] = start.to_string();
                self.fields[4] = end.max(start.saturating_add(1.day())).to_string();
            } else {
                self.fields[3] = format!("{start}T09:00");
                self.fields[4] = format!("{end}T10:00");
            }
        }
    }

    pub(super) fn input(&self) -> Result<CalendarInput, &'static str> {
        const TIME_ERROR: &str = "请输入有效的日期、时间和 IANA 时区";
        let [
            title,
            description,
            location,
            start,
            end,
            zone,
            repeat,
            reminders,
        ] = self.fields.each_ref().map(|value| value.trim());
        let zone_value = time::timezone(zone).map_err(|_| TIME_ERROR)?;
        let stamp = |value: &str| {
            if self.all_day {
                return time::date(value)
                    .map(|day| day.to_string())
                    .map_err(|_| TIME_ERROR);
            }
            let at = time::absolute(value)
                .or_else(|_| {
                    let point = DateTime::strptime("%Y-%m-%dT%H:%M", value)
                        .or_else(|_| DateTime::strptime("%Y-%m-%dT%H:%M:%S%.f", value))
                        .map_err(|_| time::Invalid)?;
                    time::local(&zone_value, point)
                })
                .map_err(|_| TIME_ERROR)?;
            Ok(time::utc(at))
        };
        let recurrence = if repeat.is_empty() {
            None
        } else {
            Some(parse_repeat(repeat, stamp)?)
        };
        let reminder_minutes = if reminders.is_empty() {
            Vec::new()
        } else {
            reminders
                .split(',')
                .map(|value| {
                    value
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| "提醒分钟用逗号分隔")
                })
                .collect::<Result<_, _>>()?
        };
        time::normalize(CalendarInput {
            kind: self.kind,
            title: title.to_owned(),
            description: optional(description),
            location: optional(location),
            time: CalendarTime {
                all_day: self.all_day,
                start: stamp(start)?,
                end: stamp(end)?,
                timezone: zone.to_owned(),
            },
            recurrence,
            reminder_minutes,
            completed: (self.kind == Kind::Task).then_some(self.completed),
        })
        .map_err(|_| "核对标题、时间顺序、重复和提醒范围")
    }

    pub(super) fn view(&self, busy: bool) -> Element<'_, Message> {
        let input = |field: Field, label: &'static str| {
            column![
                text(label).size(12),
                text_input(label, &self.fields[field.index()])
                    .on_input(move |value| Message::Field(field, value))
            ]
            .spacing(3)
            .width(Length::Fill)
        };
        let kind = if self.kind == Kind::Task {
            "任务"
        } else {
            "事件"
        };
        let mut flags = row![
            checkbox(self.all_day)
                .label("全天")
                .on_toggle(Message::AllDay)
        ]
        .spacing(12);
        if self.kind == Kind::Task {
            flags = flags.push(
                checkbox(self.completed)
                    .label("已完成")
                    .on_toggle(Message::Completed),
            );
        }
        let mut actions = row![
            button("保存")
                .style(theme::primary_button)
                .on_press_maybe((!busy).then_some(Message::Save)),
            button("关闭")
                .style(theme::ghost_button)
                .on_press_maybe((!busy).then_some(Message::Close))
        ]
        .spacing(8);
        if self.id.is_some() {
            actions = actions.push(
                button(if self.confirm {
                    "确认删除"
                } else {
                    "删除"
                })
                .style(theme::ghost_button)
                .on_press_maybe((!busy).then_some(if self.confirm {
                    Message::ConfirmDelete
                } else {
                    Message::Delete
                })),
            );
        }
        column![
            text(format!(
                "{}{kind}",
                if self.id.is_some() {
                    "编辑"
                } else {
                    "新建"
                }
            ))
            .size(17),
            input(Field::Title, "标题"),
            flags,
            row![
                input(Field::Start, "开始 YYYY-MM-DD 或 YYYY-MM-DDTHH:MM"),
                input(Field::End, "结束（全天结束日不含）")
            ]
            .spacing(8),
            input(Field::Zone, "时区，例如 Asia/Shanghai"),
            row![
                input(Field::Location, "地点"),
                input(Field::Description, "说明")
            ]
            .spacing(8),
            row![
                input(Field::Repeat, "重复，如 WEEKLY;COUNT=3;BYDAY=MO,WE"),
                input(Field::Reminders, "提前提醒分钟，逗号分隔")
            ]
            .spacing(8),
            actions
        ]
        .spacing(8)
        .into()
    }
}

fn optional(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn parse_repeat(
    value: &str,
    stamp: impl Fn(&str) -> Result<String, &'static str>,
) -> Result<Repeat, &'static str> {
    const ERROR: &str = "重复支持 DAILY、WEEKLY、MONTHLY，以及 COUNT、UNTIL、BYDAY";
    let mut chunks = value.split(';');
    let mut rule =
        serde_json::json!({"freq":chunks.next().ok_or(ERROR)?.trim().to_ascii_uppercase()});
    for chunk in chunks {
        let (key, value) = chunk.trim().split_once('=').ok_or(ERROR)?;
        let (key, value) = match key.trim().to_ascii_uppercase().as_str() {
            "COUNT" => (
                "count",
                serde_json::json!(value.parse::<u32>().map_err(|_| ERROR)?),
            ),
            "UNTIL" => ("until", serde_json::json!(stamp(value)?)),
            "BYDAY" => (
                "byDay",
                serde_json::json!(
                    value
                        .split(',')
                        .map(|day| day.trim().to_ascii_uppercase())
                        .collect::<Vec<_>>()
                ),
            ),
            _ => return Err(ERROR),
        };
        if rule.get(key).is_some() {
            return Err(ERROR);
        }
        rule[key] = value;
    }
    serde_json::from_value(rule).map_err(|_| ERROR)
}

fn format_repeat(rule: &Repeat) -> String {
    use std::fmt::Write;
    let mut value = format!("{:?}", rule.freq).to_ascii_uppercase();
    if let Some(count) = rule.count {
        let _written = write!(value, ";COUNT={count}");
    }
    if let Some(until) = &rule.until {
        let _written = write!(value, ";UNTIL={until}");
    }
    if !rule.by_day.is_empty() {
        value.push_str(";BYDAY=");
        value.push_str(
            &rule
                .by_day
                .iter()
                .map(|day| format!("{day:?}").to_ascii_uppercase())
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    value
}
