use jiff::{
    SignedDuration, Timestamp, ToSpan,
    civil::{Date, DateTime, Time, Weekday},
    tz::TimeZone,
};

use super::{CalendarInput, CalendarItem, CalendarOccurrence, CalendarTime, Day, Frequency, Kind};
use crate::time::{first_valid, parse_day, parse_instant};

pub const MAX_OCCURRENCES: usize = 2000;
const MAX_RANGE: SignedDuration = SignedDuration::from_hours(366 * 24);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalid;

pub fn absolute(value: &str) -> Result<Timestamp, Invalid> {
    parse_instant(value).map_err(|_| Invalid)
}

pub fn date(value: &str) -> Result<Date, Invalid> {
    if value.len() != 10 {
        return Err(Invalid);
    }
    let result = parse_day(value).map_err(|_| Invalid)?;
    if result.to_string() != value {
        return Err(Invalid);
    }
    Ok(result)
}

pub fn timezone(value: &str) -> Result<TimeZone, Invalid> {
    TimeZone::get(value).map_err(|_| Invalid)
}

pub fn local(zone: &TimeZone, naive: DateTime) -> Result<Timestamp, Invalid> {
    first_valid(naive, zone).ok_or(Invalid)
}

/// Matches the calendar's previous RFC3339 representation at precision 0, 3, 6 or 9.
pub fn precision(value: Timestamp) -> usize {
    let nanos = value.subsec_nanosecond().unsigned_abs();
    if nanos == 0 {
        0
    } else if nanos.is_multiple_of(1_000_000) {
        3
    } else if nanos.is_multiple_of(1_000) {
        6
    } else {
        9
    }
}

pub fn utc(value: Timestamp) -> String {
    format!("{value:.digits$}", digits = precision(value))
}

pub fn plus_zero(value: Timestamp) -> String {
    let mut text = utc(value);
    text.pop();
    text.push_str("+00:00");
    text
}

fn local_times(value: &CalendarTime, zone: &TimeZone) -> Result<(DateTime, DateTime), Invalid> {
    if value.all_day {
        return Ok((
            date(&value.start)?.to_datetime(Time::midnight()),
            date(&value.end)?.to_datetime(Time::midnight()),
        ));
    }
    Ok((
        zone.to_datetime(absolute(&value.start)?),
        zone.to_datetime(absolute(&value.end)?),
    ))
}

pub fn normalize(mut input: CalendarInput) -> Result<CalendarInput, Invalid> {
    input.title = input.title.trim().to_owned();
    if !(1..=200).contains(&input.title.chars().count())
        || input.description.as_ref().is_some_and(|v| v.len() > 8192)
        || input.location.as_ref().is_some_and(|v| v.len() > 2048)
        || input.reminder_minutes.len() > 5
        || input.reminder_minutes.iter().any(|v| *v > 10080)
    {
        return Err(Invalid);
    }
    let zone = timezone(&input.time.timezone)?;
    let (start, end) = local_times(&input.time, &zone)?;
    if input.time.all_day {
        if end <= start {
            return Err(Invalid);
        }
    } else {
        let start = absolute(&input.time.start)?;
        let end = absolute(&input.time.end)?;
        if end <= start {
            return Err(Invalid);
        }
        input.time.start = utc(start);
        input.time.end = utc(end);
    }
    if let Some(repeat) = &mut input.recurrence {
        if repeat.count.is_some_and(|n| !(1..=1000).contains(&n))
            || repeat.count.is_some() && repeat.until.is_some()
        {
            return Err(Invalid);
        }
        if let Some(until) = &mut repeat.until {
            if input.time.all_day {
                if date(until)? < start.date() {
                    return Err(Invalid);
                }
            } else {
                let deadline = absolute(until)?;
                if deadline < absolute(&input.time.start)? {
                    return Err(Invalid);
                }
                *until = utc(deadline);
            }
        }
        repeat.by_day.sort_unstable();
        repeat.by_day.dedup();
    }
    input.reminder_minutes.sort_unstable();
    input.reminder_minutes.dedup();
    if input.kind == Kind::Task {
        input.completed = Some(input.completed.unwrap_or(false));
    } else if input.completed.is_some() {
        return Err(Invalid);
    }
    Ok(input)
}

const fn weekday(value: Weekday) -> Day {
    match value {
        Weekday::Monday => Day::Mo,
        Weekday::Tuesday => Day::Tu,
        Weekday::Wednesday => Day::We,
        Weekday::Thursday => Day::Th,
        Weekday::Friday => Day::Fr,
        Weekday::Saturday => Day::Sa,
        Weekday::Sunday => Day::Su,
    }
}

pub fn range(from: &str, to: &str) -> Result<(Timestamp, Timestamp), Invalid> {
    let (from, to) = (absolute(from)?, absolute(to)?);
    if to <= from || to.duration_since(from) > MAX_RANGE {
        return Err(Invalid);
    }
    Ok((from, to))
}

/// Appends overlapping occurrences without expanding unbounded future series.
pub fn expand(
    item: &CalendarItem,
    from: Timestamp,
    to: Timestamp,
    out: &mut Vec<CalendarOccurrence>,
) -> Result<(), Invalid> {
    let value = &item.calendar.time;
    let zone = timezone(&value.timezone)?;
    let (start, end) = local_times(value, &zone)?;
    let emit = |cursor: Date, out: &mut Vec<CalendarOccurrence>| -> Result<(), Invalid> {
        let day_offset = cursor.duration_since(start.date()).as_secs() / 86_400;
        let (a, b) = if day_offset == 0 && !value.all_day {
            (absolute(&value.start)?, absolute(&value.end)?)
        } else {
            let a = local(&zone, cursor.to_datetime(start.time()))?;
            let b = local(
                &zone,
                end.checked_add(day_offset.days()).map_err(|_| Invalid)?,
            )?;
            (a, b)
        };
        if b > a && a < to && b > from {
            if out.len() >= MAX_OCCURRENCES {
                return Err(Invalid);
            }
            out.push(CalendarOccurrence {
                item: item.clone(),
                occurrence_id: format!("{}:{}", item.id, cursor.strftime("%Y%m%d")),
                start_at: utc(a),
                end_at: utc(b),
            });
        }
        Ok(())
    };
    let Some(rule) = &item.calendar.recurrence else {
        return emit(start.date(), out);
    };
    let until_date = if value.all_day {
        rule.until.as_deref().map(date).transpose()?
    } else {
        None
    };
    let until_stamp = if value.all_day {
        None
    } else {
        rule.until.as_deref().map(absolute).transpose()?
    };
    let first_day = start.date();
    let last_day = zone.to_datetime(to).date();
    let days = end.date().duration_since(first_day).as_secs() / 86_400 + 1;
    let from_day = zone.to_datetime(from).date().saturating_sub(days.days());
    let mut day = if rule.count.is_some() {
        first_day
    } else {
        first_day.max(from_day)
    };
    let mut seen = 0;
    while day <= last_day && until_date.is_none_or(|until| day <= until) {
        let matches = day == first_day
            || if rule.by_day.is_empty() {
                match rule.freq {
                    Frequency::Daily => true,
                    Frequency::Weekly => day.weekday() == first_day.weekday(),
                    Frequency::Monthly => day.day() == first_day.day(),
                }
            } else {
                rule.by_day.contains(&weekday(day.weekday()))
            };
        if matches {
            let stamp = if day == first_day && !value.all_day {
                absolute(&value.start)?
            } else {
                local(&zone, day.to_datetime(start.time()))?
            };
            if until_stamp.is_some_and(|until| stamp > until) {
                break;
            }
            seen += 1;
            if rule.count.is_some_and(|count| seen > count) {
                break;
            }
            emit(day, out)?;
        }
        let Ok(next) = day.tomorrow() else {
            break;
        };
        day = next;
    }
    Ok(())
}
