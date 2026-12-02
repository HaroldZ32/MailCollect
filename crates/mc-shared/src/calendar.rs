//! Local calendar and invitation wire contracts.

pub mod time;

use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Event,
    Task,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CalendarTime {
    pub all_day: bool,
    pub start: String,
    pub end: String,
    pub timezone: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Frequency {
    Daily,
    Weekly,
    Monthly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Day {
    Mo,
    Tu,
    We,
    Th,
    Fr,
    Sa,
    Su,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Repeat {
    pub freq: Frequency,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_day: Vec<Day>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CalendarInput {
    pub kind: Kind,
    pub title: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub time: CalendarTime,
    pub recurrence: Option<Repeat>,
    #[serde(default)]
    pub reminder_minutes: Vec<u32>,
    pub completed: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct CalendarPatch {
    pub title: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub description: Option<Option<String>>,
    #[serde(deserialize_with = "nullable")]
    pub location: Option<Option<String>>,
    pub time: Option<CalendarTime>,
    #[serde(deserialize_with = "nullable")]
    pub recurrence: Option<Option<Repeat>>,
    pub reminder_minutes: Option<Vec<u32>>,
    pub completed: Option<bool>,
}

fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

impl CalendarPatch {
    pub fn apply(self, item: &mut CalendarInput) -> bool {
        let mut supplied = false;
        macro_rules! take {
            ($field:ident) => {
                if let Some(value) = self.$field {
                    item.$field = value;
                    supplied = true;
                }
            };
        }
        take!(title);
        take!(description);
        take!(location);
        take!(time);
        take!(recurrence);
        take!(reminder_minutes);
        if self.completed.is_some() {
            item.completed = self.completed;
            supplied = true;
        }
        supplied
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarItem {
    pub id: String,
    pub uid: String,
    pub revision: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(flatten)]
    pub calendar: CalendarInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarOccurrence {
    pub item: CalendarItem,
    pub occurrence_id: String,
    pub start_at: String,
    pub end_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Items<T> {
    pub items: Vec<T>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub item: CalendarItem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Response {
    Pending,
    Accepted,
    Tentative,
    Declined,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplyStatus {
    Accepted,
    Tentative,
    Declined,
}

impl From<ReplyStatus> for Response {
    fn from(value: ReplyStatus) -> Self {
        match value {
            ReplyStatus::Accepted => Self::Accepted,
            ReplyStatus::Tentative => Self::Tentative,
            ReplyStatus::Declined => Self::Declined,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteView {
    pub id: String,
    pub account_id: String,
    pub message_id: String,
    pub uid: String,
    pub organizer: String,
    pub title: String,
    pub time: CalendarTime,
    pub sequence: u32,
    pub revision: String,
    pub response: Response,
    pub event_id: Option<String>,
    pub actionable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Respond {
    pub status: ReplyStatus,
    pub revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub invite: InviteView,
    pub outbox_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ImportReceipt {
    pub imported: usize,
    pub duplicates: usize,
}
