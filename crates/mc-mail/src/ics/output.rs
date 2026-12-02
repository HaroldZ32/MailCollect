use super::Invalid;
use mc_shared::calendar::{CalendarInput, CalendarItem, CalendarTime, Kind, ReplyStatus, time};

pub struct CalendarWriter<W>(W);

impl<W: std::io::Write> CalendarWriter<W> {
    pub fn new(mut output: W) -> Result<Self, Invalid> {
        output
            .write_all(begin(None).as_bytes())
            .map_err(|_| Invalid)?;
        Ok(Self(output))
    }

    pub fn item(&mut self, item: &CalendarItem) -> Result<(), Invalid> {
        let mut component = String::new();
        append(&mut component, item)?;
        self.0.write_all(component.as_bytes()).map_err(|_| Invalid)
    }

    pub fn finish(mut self) -> Result<(), Invalid> {
        self.0.write_all(b"END:VCALENDAR\r\n").map_err(|_| Invalid)
    }
}

pub fn serialize<'a>(
    items: impl IntoIterator<Item = &'a CalendarItem>,
) -> Result<Vec<u8>, Invalid> {
    let mut output = Vec::new();
    let mut writer = CalendarWriter::new(&mut output)?;
    for item in items {
        writer.item(item)?;
    }
    writer.finish()?;
    Ok(output)
}

pub fn reply(
    uid: &str,
    organizer: &str,
    attendee: &str,
    sequence: u32,
    value: &CalendarInput,
    status: ReplyStatus,
) -> Result<Vec<u8>, Invalid> {
    if [organizer, attendee].into_iter().any(|address| {
        !address.contains('@') || address.contains(['\r', '\n', '\0', ':', ';', ',', ' '])
    }) {
        return Err(Invalid);
    }
    let mut output = begin(Some("REPLY"));
    line(&mut output, "BEGIN:VEVENT");
    line(&mut output, &format!("UID:{}", escape(uid)));
    line(
        &mut output,
        &format!(
            "DTSTAMP:{}",
            jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ")
        ),
    );
    line(&mut output, &format!("SEQUENCE:{sequence}"));
    line(&mut output, &format!("ORGANIZER:mailto:{organizer}"));
    let status = match status {
        ReplyStatus::Accepted => "ACCEPTED",
        ReplyStatus::Tentative => "TENTATIVE",
        ReplyStatus::Declined => "DECLINED",
    };
    line(
        &mut output,
        &format!("ATTENDEE;PARTSTAT={status}:mailto:{attendee}"),
    );
    times(&mut output, &value.time, "DTEND")?;
    line(&mut output, "END:VEVENT");
    line(&mut output, "END:VCALENDAR");
    Ok(output.into_bytes())
}

fn begin(method: Option<&str>) -> String {
    let mut value = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//MailCollect//Local Calendar//EN\r\n",
    );
    if let Some(method) = method {
        line(&mut value, &format!("METHOD:{method}"));
    }
    value
}

fn append(out: &mut String, item: &CalendarItem) -> Result<(), Invalid> {
    let value = &item.calendar;
    let (component, end) = match value.kind {
        Kind::Event => ("VEVENT", "DTEND"),
        Kind::Task => ("VTODO", "DUE"),
    };
    line(out, &format!("BEGIN:{component}"));
    line(out, &format!("UID:{}", escape(&item.uid)));
    line(
        out,
        &format!(
            "DTSTAMP:{}",
            time::absolute(&item.updated_at)
                .map_err(|_| Invalid)?
                .strftime("%Y%m%dT%H%M%SZ")
        ),
    );
    line(out, &format!("SUMMARY:{}", escape(&value.title)));
    if let Some(value) = &value.description {
        line(out, &format!("DESCRIPTION:{}", escape(value)));
    }
    if let Some(value) = &value.location {
        line(out, &format!("LOCATION:{}", escape(value)));
    }
    times(out, &value.time, end)?;
    if let Some(rule) = &value.recurrence {
        let mut fields = vec![format!("FREQ={:?}", rule.freq).to_ascii_uppercase()];
        if let Some(count) = rule.count {
            fields.push(format!("COUNT={count}"));
        }
        if let Some(until) = &rule.until {
            fields.push(format!("UNTIL={}", stamp(until, value.time.all_day)?));
        }
        if !rule.by_day.is_empty() {
            fields.push(format!(
                "BYDAY={}",
                rule.by_day
                    .iter()
                    .map(|part| format!("{part:?}").to_ascii_uppercase())
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        line(out, &format!("RRULE:{}", fields.join(";")));
    }
    if value.kind == Kind::Task {
        line(
            out,
            if value.completed == Some(true) {
                "STATUS:COMPLETED"
            } else {
                "STATUS:NEEDS-ACTION"
            },
        );
    }
    for offset in &value.reminder_minutes {
        line(out, "BEGIN:VALARM");
        line(out, "ACTION:DISPLAY");
        line(out, "DESCRIPTION:MailCollect reminder");
        line(out, &format!("TRIGGER:-PT{offset}M"));
        line(out, "END:VALARM");
    }
    line(out, &format!("END:{component}"));
    Ok(())
}

fn times(out: &mut String, value: &CalendarTime, end_name: &str) -> Result<(), Invalid> {
    line(out, &format!("X-MAILCOLLECT-TZID:{}", value.timezone));
    let parameter = if value.all_day { ";VALUE=DATE" } else { "" };
    line(
        out,
        &format!("DTSTART{parameter}:{}", stamp(&value.start, value.all_day)?),
    );
    line(
        out,
        &format!(
            "{end_name}{parameter}:{}",
            stamp(&value.end, value.all_day)?
        ),
    );
    Ok(())
}

fn stamp(raw: &str, all_day: bool) -> Result<String, Invalid> {
    if all_day {
        Ok(time::date(raw)
            .map_err(|_| Invalid)?
            .strftime("%Y%m%d")
            .to_string())
    } else {
        let stamp = time::absolute(raw).map_err(|_| Invalid)?;
        let width = time::precision(stamp);
        let pattern = match width {
            3 => "%Y%m%dT%H%M%S%.3fZ",
            6 => "%Y%m%dT%H%M%S%.6fZ",
            9 => "%Y%m%dT%H%M%S%.9fZ",
            _ => "%Y%m%dT%H%M%SZ",
        };
        Ok(stamp.strftime(pattern).to_string())
    }
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(['\r', '\n'], "\\n")
        .replace(';', "\\;")
        .replace(',', "\\,")
}

fn line(out: &mut String, value: &str) {
    let mut used = 0;
    for character in value.chars() {
        if used + character.len_utf8() > 75 {
            out.push_str("\r\n ");
            used = 1;
        }
        out.push(character);
        used += character.len_utf8();
    }
    out.push_str("\r\n");
}
