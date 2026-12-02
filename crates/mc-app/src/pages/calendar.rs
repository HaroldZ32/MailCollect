//! Local calendar native client.

mod editor;
mod file;
mod view;

use iced::Task;
use jiff::{
    Timestamp, ToSpan,
    civil::{Date, Time},
    tz::TimeZone,
};
use mc_shared::{
    calendar::{CalendarOccurrence, ImportReceipt, Item, Items, Kind, time},
    domain::UserProfile,
};
use serde_json::Value;

use crate::net::{ApiClient, NetError, path_segment};
use editor::{Editor, Field};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Month,
    Week,
    Agenda,
}

#[derive(Debug, Clone)]
pub enum Message {
    Mode(Mode),
    Move(i32),
    Today,
    Timezone(String),
    Load(u64, Result<Items<CalendarOccurrence>, NetError>),
    Profile(Result<Value, NetError>),
    New(Kind),
    Edit(String),
    Loaded(u64, Result<Item, NetError>),
    Close,
    Field(Field, String),
    AllDay(bool),
    Completed(bool),
    Save,
    Delete,
    ConfirmDelete,
    Saved(Result<Item, NetError>),
    Deleted(Result<Value, NetError>),
    File(String),
    Import,
    Export,
    Transferred(Result<String, NetError>),
    Print,
}

fn zoned_text(stamp: Timestamp, zone: &TimeZone) -> String {
    let pattern = match time::precision(stamp) {
        3 => "%Y-%m-%dT%H:%M:%S%.3f%:z",
        6 => "%Y-%m-%dT%H:%M:%S%.6f%:z",
        9 => "%Y-%m-%dT%H:%M:%S%.9f%:z",
        _ => "%Y-%m-%dT%H:%M:%S%:z",
    };
    stamp
        .to_zoned_datetime(zone.clone())
        .strftime(pattern)
        .to_string()
}

pub struct Calendar {
    client: Option<ApiClient>,
    mode: Mode,
    day: Date,
    zone: String,
    zone_input: String,
    revision: u64,
    edit_revision: u64,
    items: Vec<CalendarOccurrence>,
    editor: Option<Editor>,
    file: String,
    busy: bool,
    loading: bool,
    error: Option<String>,
    notice: Option<String>,
    profile_loaded: bool,
}

impl Calendar {
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            mode: Mode::Month,
            day: TimeZone::UTC.to_datetime(Timestamp::now()).date(),
            zone: "UTC".to_owned(),
            zone_input: "UTC".to_owned(),
            revision: 0,
            edit_revision: 0,
            items: Vec::new(),
            editor: None,
            file: String::new(),
            busy: false,
            loading: false,
            error: None,
            notice: None,
            profile_loaded: false,
        }
    }

    pub fn mount(&mut self) -> Task<Message> {
        let load = self.load();
        if self.profile_loaded {
            return load;
        }
        let Some(client) = self.client.clone() else {
            return load;
        };
        Task::batch([
            load,
            Task::perform(
                async move { client.get_json("/api/profile").await },
                Message::Profile,
            ),
        ])
    }

    fn days(&self) -> (Date, Date) {
        let monday = |date: Date| {
            date.saturating_sub(i64::from(date.weekday().to_monday_zero_offset()).days())
        };
        let (first, length) = match self.mode {
            Mode::Month => (monday(self.day.first_of_month()), 42),
            Mode::Week => (monday(self.day), 7),
            Mode::Agenda => (self.day, 30),
        };
        (first, first.saturating_add(length.days()))
    }

    fn range(&self) -> Option<(Timestamp, Timestamp)> {
        let zone = time::timezone(&self.zone).ok()?;
        let (first, last) = self.days();
        Some((
            time::local(&zone, first.to_datetime(Time::midnight())).ok()?,
            time::local(&zone, last.to_datetime(Time::midnight())).ok()?,
        ))
    }

    pub fn print_document(&self) -> Option<mc_shared::print::PrintDocument> {
        if !self.profile_loaded || self.loading || self.zone_input != self.zone {
            return None;
        }
        let (from, to) = self.range()?;
        Some(mc_shared::print::PrintDocument::Calendar {
            from: time::plus_zero(from),
            to: time::plus_zero(to),
            timezone: self.zone.clone(),
        })
    }

    pub fn load(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        let Some((from, to)) = self.range() else {
            self.error = Some("日历日期或时区不合法".to_owned());
            return Task::none();
        };
        self.revision = self.revision.wrapping_add(1);
        self.loading = true;
        let revision = self.revision;
        let path = format!(
            "/api/calendar?from={}&to={}",
            path_segment(&time::plus_zero(from)),
            path_segment(&time::plus_zero(to))
        );
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Load(revision, result)
        })
    }

    pub fn update(&mut self, event: Message) -> Task<Message> {
        match event {
            Message::Print => {}
            Message::Mode(mode) => {
                self.mode = mode;
                return self.load();
            }
            Message::Move(step) => {
                self.day = match self.mode {
                    Mode::Month => self
                        .day
                        .first_of_month()
                        .saturating_add(i64::from(step).months()),
                    Mode::Week => self.day.saturating_add(i64::from(step).weeks()),
                    Mode::Agenda => self.day.saturating_add((30 * i64::from(step)).days()),
                };
                return self.load();
            }
            Message::Today => {
                let zone = time::timezone(&self.zone).unwrap_or(TimeZone::UTC);
                self.day = zone.to_datetime(Timestamp::now()).date();
                return self.load();
            }
            Message::Timezone(value) => {
                self.zone_input = value;
                if time::timezone(&self.zone_input).is_ok() {
                    self.zone.clone_from(&self.zone_input);
                    return self.load();
                }
            }
            Message::Profile(result) => {
                self.profile_loaded = result.is_ok();
                if let Ok(value) = result
                    && let Some(profile) = value.get("profile")
                    && let Ok(profile) = serde_json::from_value::<UserProfile>(profile.clone())
                    && time::timezone(&profile.timezone).is_ok()
                {
                    self.zone = profile.timezone;
                    self.zone_input = self.zone.clone();
                    return self.update(Message::Today);
                }
            }
            Message::Load(revision, result) if revision == self.revision => {
                self.loading = false;
                match result {
                    Ok(items) => {
                        self.items = items.items;
                        self.error = None;
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Message::Load(..) => {}
            Message::New(kind) => {
                self.edit_revision = self.edit_revision.wrapping_add(1);
                self.editor = Some(Editor::new(kind, self.day, &self.zone));
            }
            Message::Edit(id) => {
                let Some(client) = self.client.clone() else {
                    return Task::none();
                };
                self.edit_revision = self.edit_revision.wrapping_add(1);
                let revision = self.edit_revision;
                let path = format!("/api/calendar/{}", path_segment(&id));
                return Task::perform(async move { client.get_json(&path).await }, move |result| {
                    Message::Loaded(revision, result)
                });
            }
            Message::Loaded(revision, result) if revision == self.edit_revision => match result {
                Ok(value) => self.editor = Some(Editor::from(value.item)),
                Err(error) => self.error = Some(error.to_string()),
            },
            Message::Loaded(..) => {}
            Message::Close => {
                self.edit_revision = self.edit_revision.wrapping_add(1);
                self.editor = None;
            }
            Message::Field(field, value) => {
                if let Some(editor) = self.editor.as_mut() {
                    editor.set(field, value);
                }
            }
            Message::AllDay(value) => {
                if let Some(editor) = self.editor.as_mut() {
                    editor.all_day(value);
                }
            }
            Message::Completed(value) => {
                if let Some(editor) = self.editor.as_mut() {
                    editor.completed = value;
                }
            }
            Message::Save => return self.save(),
            Message::Delete => {
                if let Some(editor) = self.editor.as_mut() {
                    editor.confirm = true;
                }
            }
            Message::ConfirmDelete => return self.delete(),
            Message::Saved(result) => {
                self.busy = false;
                match result {
                    Ok(_) => {
                        self.editor = None;
                        return self.load();
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Message::Deleted(result) => {
                self.busy = false;
                match result {
                    Ok(_) => {
                        self.editor = None;
                        return self.load();
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Message::File(value) => self.file = value,
            Message::Import => return self.transfer(true),
            Message::Export => return self.transfer(false),
            Message::Transferred(result) => {
                self.busy = false;
                match result {
                    Ok(notice) => {
                        self.notice = Some(notice);
                        return self.load();
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
        }
        Task::none()
    }

    fn save(&mut self) -> Task<Message> {
        if self.busy {
            return Task::none();
        }
        let (Some(client), Some(editor)) = (self.client.clone(), self.editor.as_ref()) else {
            return Task::none();
        };
        let input = match editor.input() {
            Ok(value) => value,
            Err(error) => {
                self.error = Some(error.to_owned());
                return Task::none();
            }
        };
        let id = editor.id.clone();
        self.busy = true;
        Task::perform(
            async move {
                if let Some(id) = id {
                    let path = format!("/api/calendar/{}", path_segment(&id));
                    let mut patch = serde_json::json!(input);
                    if let Some(body) = patch.as_object_mut() {
                        body.remove("kind");
                        if input.kind == Kind::Event {
                            body.remove("completed");
                        }
                    }
                    client.patch_json(&path, &patch).await
                } else {
                    client.post_json("/api/calendar", &input).await
                }
            },
            Message::Saved,
        )
    }

    fn delete(&mut self) -> Task<Message> {
        if self.busy {
            return Task::none();
        }
        let (Some(client), Some(id)) = (
            self.client.clone(),
            self.editor
                .as_ref()
                .filter(|editor| editor.confirm)
                .and_then(|editor| editor.id.as_ref()),
        ) else {
            return Task::none();
        };
        let path = format!("/api/calendar/{}", path_segment(id));
        self.busy = true;
        Task::perform(
            async move { client.delete_json(&path).await },
            Message::Deleted,
        )
    }

    fn transfer(&mut self, import: bool) -> Task<Message> {
        if self.busy || self.file.trim().is_empty() {
            return Task::none();
        }
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        let file = std::path::PathBuf::from(self.file.trim());
        self.busy = true;
        Task::perform(
            async move {
                if import {
                    let part = file::part(&file).await.map_err(NetError::decode)?;
                    let receipt: ImportReceipt = client
                        .post_multipart(
                            "/api/io/ics",
                            reqwest::multipart::Form::new().part("file", part),
                        )
                        .await?;
                    Ok(format!(
                        "导入 {} 项，重复 {} 项",
                        receipt.imported, receipt.duplicates
                    ))
                } else {
                    let bytes = client.get_bytes("/api/io/ics").await?;
                    let mut output = tokio::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&file)
                        .await
                        .map_err(NetError::decode)?;
                    use tokio::io::AsyncWriteExt;
                    output.write_all(&bytes).await.map_err(NetError::decode)?;
                    Ok("日历已导出".to_owned())
                }
            },
            Message::Transferred,
        )
    }
}
