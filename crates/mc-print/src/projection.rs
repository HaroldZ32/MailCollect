use jiff::{SignedDuration, Timestamp, tz::TimeZone};

use crate::layout::Style;

/// An ordinary mail projected onto sanitized, offline text and attachment names.
pub struct Mail<'a> {
    pub subject: &'a str,
    pub sender: &'a str,
    pub recipients: &'a str,
    pub sent_at: &'a str,
    pub body: &'a str,
    pub attachment_names: &'a [&'a str],
}

/// One already resolved occurrence. Times are absolute before print formatting.
pub struct CalendarEntry<'a> {
    pub title: &'a str,
    pub start: Timestamp,
    pub end: Timestamp,
    pub location: &'a str,
    pub notes: &'a str,
}

/// A frozen calendar projection with a validated display period and time zone.
pub struct Calendar<'a> {
    from: Timestamp,
    to: Timestamp,
    zone: TimeZone,
    entries: &'a [CalendarEntry<'a>],
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectionError {
    #[error("calendar range must be nonempty and at most 366 days")]
    Range,
    #[error("invalid IANA time zone")]
    Timezone,
    #[error("too many calendar occurrences; narrow the range")]
    Events,
}

impl<'a> Calendar<'a> {
    /// Validates the half-open calendar range and the requested display zone.
    pub fn new(
        from: Timestamp,
        to: Timestamp,
        timezone: &str,
        entries: &'a [CalendarEntry<'a>],
    ) -> Result<Self, ProjectionError> {
        if from >= to || to.duration_since(from) > SignedDuration::from_hours(366 * 24) {
            return Err(ProjectionError::Range);
        }
        let zone = TimeZone::get(timezone).map_err(|_| ProjectionError::Timezone)?;
        if entries.len() > 2000 {
            return Err(ProjectionError::Events);
        }
        Ok(Self {
            from,
            to,
            zone,
            entries,
        })
    }
}

/// Only text reaches the engine. It does no HTML interpretation, image loading or I/O.
pub enum Document<'a> {
    Mail(Mail<'a>),
    Calendar(Calendar<'a>),
}

pub(crate) fn blocks(
    document: Document<'_>,
    push: &mut impl FnMut(Style, &str) -> Result<(), crate::RenderError>,
) -> Result<(), crate::RenderError> {
    match document {
        Document::Mail(mail) => {
            push(
                Style::Title,
                if mail.subject.trim().is_empty() {
                    "（无主题）"
                } else {
                    mail.subject
                },
            )?;
            if !mail.sender.trim().is_empty() {
                push(Style::Metadata, &format!("发件人：{}", mail.sender))?;
            }
            if !mail.recipients.trim().is_empty() {
                push(Style::Metadata, &format!("收件人：{}", mail.recipients))?;
            }
            if !mail.sent_at.trim().is_empty() {
                push(Style::Metadata, &format!("时间：{}", mail.sent_at))?;
            }
            push(Style::Body, mail.body)?;
            let mut names = mail
                .attachment_names
                .iter()
                .filter(|name| !name.trim().is_empty());
            if let Some(first) = names.next() {
                push(Style::Heading, "附件")?;
                for name in std::iter::once(first).chain(names) {
                    push(Style::Metadata, name)?;
                }
            }
        }
        Document::Calendar(calendar) => {
            push(Style::Title, "日历日程")?;
            let timestamp = |date: Timestamp| {
                date.to_zoned_datetime(calendar.zone.clone())
                    .strftime("%Y-%m-%d %H:%M %z")
                    .to_string()
            };
            push(
                Style::Metadata,
                &format!(
                    "{} 至 {}（{}，结束时间不含）",
                    timestamp(calendar.from),
                    timestamp(calendar.to),
                    calendar.zone.iana_name().unwrap_or("UTC")
                ),
            )?;
            let mut entries: Vec<_> = calendar
                .entries
                .iter()
                .filter(|entry| entry.start < calendar.to && entry.end > calendar.from)
                .collect();
            entries.sort_by_key(|entry| entry.start);
            if entries.is_empty() {
                push(Style::Body, "所选时段没有日程。")?;
            }
            for entry in entries {
                push(
                    Style::Heading,
                    if entry.title.trim().is_empty() {
                        "（无标题日程）"
                    } else {
                        entry.title
                    },
                )?;
                push(
                    Style::Metadata,
                    &format!("{} 至 {}", timestamp(entry.start), timestamp(entry.end)),
                )?;
                if !entry.location.trim().is_empty() {
                    push(Style::Metadata, &format!("地点：{}", entry.location))?;
                }
                if !entry.notes.trim().is_empty() {
                    push(Style::Body, entry.notes)?;
                }
            }
        }
    }
    Ok(())
}
