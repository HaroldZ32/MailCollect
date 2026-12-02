use std::{collections::BTreeMap, io::BufRead};

use super::Invalid;
use jiff::{
    SignedDuration,
    civil::{Date, DateTime},
    tz::TimeZone,
};
use mc_shared::calendar::{CalendarInput, CalendarTime, Kind, Repeat, time};

const RECORD_LIMIT: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Request,
    Cancel,
    Reply,
    Other,
}

pub struct Component {
    pub uid: String,
    pub input: CalendarInput,
    pub organizer: Option<String>,
    pub sequence: u32,
    pub actionable: bool,
    pub has_time: bool,
}

/// Visits one bounded component at a time after validating the VCALENDAR envelope.
pub fn records(
    mut input: impl BufRead,
    mut visit: impl FnMut(Method, &str) -> Result<(), Invalid>,
) -> Result<(), Invalid> {
    let mut raw = Vec::new();
    let mut logical = String::new();
    let mut record = String::new();
    let mut opened = false;
    let mut closed = false;
    let mut skipping_zone = false;
    let mut method = Method::Other;
    let mut version = false;
    let mut line = |line: &str| -> Result<(), Invalid> {
        if line.is_empty() {
            return Ok(());
        }
        if !record.is_empty() {
            if record.len() + line.len() + 1 > RECORD_LIMIT {
                return Err(Invalid);
            }
            record.push_str(line);
            record.push('\n');
            if line.eq_ignore_ascii_case("END:VEVENT") || line.eq_ignore_ascii_case("END:VTODO") {
                visit(method, &record)?;
                record.clear();
            }
        } else if skipping_zone {
            if line.eq_ignore_ascii_case("END:VTIMEZONE") {
                skipping_zone = false;
            }
        } else {
            if !opened {
                if !line.eq_ignore_ascii_case("BEGIN:VCALENDAR") {
                    return Err(Invalid);
                }
                opened = true;
            } else if closed {
                return Err(Invalid);
            } else if line.eq_ignore_ascii_case("END:VCALENDAR") {
                closed = true;
            } else if line.eq_ignore_ascii_case("BEGIN:VTIMEZONE") {
                skipping_zone = true;
            } else if line.eq_ignore_ascii_case("BEGIN:VEVENT")
                || line.eq_ignore_ascii_case("BEGIN:VTODO")
            {
                record.push_str(line);
                record.push('\n');
            } else {
                let Some((name, value)) = line.split_once(':') else {
                    return Err(Invalid);
                };
                if name.eq_ignore_ascii_case("VERSION") {
                    if value != "2.0" || version {
                        return Err(Invalid);
                    }
                    version = true;
                }
                if name.eq_ignore_ascii_case("METHOD") {
                    method = match value.to_ascii_uppercase().as_str() {
                        "REQUEST" => Method::Request,
                        "CANCEL" => Method::Cancel,
                        "REPLY" => Method::Reply,
                        _ => Method::Other,
                    };
                }
                if name.eq_ignore_ascii_case("BEGIN") || name.eq_ignore_ascii_case("END") {
                    return Err(Invalid);
                }
            }
        }
        Ok(())
    };
    loop {
        raw.clear();
        loop {
            let available = input.fill_buf().map_err(|_| Invalid)?;
            if available.is_empty() {
                break;
            }
            let end = available.iter().position(|byte| *byte == b'\n');
            let length = end.map_or(available.len(), |index| index + 1);
            if raw.len() + length > RECORD_LIMIT {
                return Err(Invalid);
            }
            raw.extend_from_slice(&available[..length]);
            input.consume(length);
            if end.is_some() {
                break;
            }
        }
        if raw.is_empty() {
            break;
        }
        let text = std::str::from_utf8(&raw)
            .map_err(|_| Invalid)?
            .trim_end_matches(['\r', '\n']);
        if let Some(rest) = text.strip_prefix([' ', '\t']) {
            if logical.is_empty() || logical.len() + rest.len() > RECORD_LIMIT {
                return Err(Invalid);
            }
            logical.push_str(rest);
        } else {
            line(&logical)?;
            logical.clear();
            logical.push_str(text);
        }
    }
    line(&logical)?;
    if !opened || !closed || !version || !record.is_empty() || skipping_zone {
        return Err(Invalid);
    }
    Ok(())
}

pub fn parse(input: impl BufRead, zone: &str) -> Result<Vec<(String, CalendarInput)>, Invalid> {
    let mut items = Vec::new();
    records(input, |method, raw| {
        if method != Method::Other {
            return Err(Invalid);
        }
        let component = parse_record(raw, zone, false)?;
        items.push((component.uid, component.input));
        Ok(())
    })?;
    Ok(items)
}

pub fn parse_record(raw: &str, fallback: &str, invite: bool) -> Result<Component, Invalid> {
    component(raw, fallback, invite, false)
}

pub fn parse_invite(raw: &str, fallback: &str, method: Method) -> Result<Component, Invalid> {
    component(raw, fallback, true, method == Method::Cancel)
}

fn component(raw: &str, fallback: &str, invite: bool, cancel: bool) -> Result<Component, Invalid> {
    let mut lines = raw.lines();
    let kind = match lines.next().map(str::to_ascii_uppercase).as_deref() {
        Some("BEGIN:VEVENT") => Kind::Event,
        Some("BEGIN:VTODO") if !invite => Kind::Task,
        _ => return Err(Invalid),
    };
    let mut values = BTreeMap::new();
    let mut reminder = Vec::new();
    let mut alarm = false;
    let mut actionable = true;
    let mut closed = false;
    for line in lines {
        let (key, value) = property(line)?;
        let (name, parameters) = key.split_once(';').unwrap_or((key, ""));
        let name = name.to_ascii_uppercase();
        if closed {
            return Err(Invalid);
        }
        match name.as_str() {
            "BEGIN" if value.eq_ignore_ascii_case("VALARM") && !alarm => {
                alarm = true;
                continue;
            }
            "END" if value.eq_ignore_ascii_case("VALARM") && alarm => {
                alarm = false;
                continue;
            }
            "END"
                if !alarm
                    && (kind == Kind::Event && value.eq_ignore_ascii_case("VEVENT")
                        || kind == Kind::Task && value.eq_ignore_ascii_case("VTODO")) =>
            {
                closed = true;
                continue;
            }
            "BEGIN" | "END" => return Err(Invalid),
            _ => {}
        }
        if alarm {
            if name == "TRIGGER" {
                if !parameters.is_empty() || !value.starts_with('-') {
                    return Err(Invalid);
                }
                reminder.push(alarm_minutes(&value[1..])?);
            }
            continue;
        }
        match name.as_str() {
            "EXDATE" | "RDATE" | "EXRULE" | "RECURRENCE-ID" => {
                if !invite {
                    return Err(Invalid);
                }
                actionable = false;
            }
            "UID" | "SUMMARY" | "DESCRIPTION" | "LOCATION" | "DTSTART" | "DTEND" | "DUE"
            | "RRULE" | "ORGANIZER" | "SEQUENCE" | "STATUS" | "X-MAILCOLLECT-TZID"
                if values.insert(name.clone(), (parameters, value)).is_some() =>
            {
                return Err(Invalid);
            }
            _ => {}
        }
    }
    if !closed || alarm {
        return Err(Invalid);
    }
    let value = |name| values.get(name).map(|(_, v)| *v);
    let uid = unescape(value("UID").ok_or(Invalid)?)?;
    if uid.is_empty() || uid.len() > 1024 || uid.contains(['\r', '\n', '\0']) {
        return Err(Invalid);
    }
    let organizer = value("ORGANIZER")
        .and_then(|v| v.split_once(':'))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("mailto"))
        .map(|(_, v)| v.trim().to_ascii_lowercase());
    let sequence =
        value("SEQUENCE").map_or(Ok(0), |value| value.parse::<u32>().map_err(|_| Invalid))?;
    if sequence > i32::MAX as u32 {
        return Err(Invalid);
    }
    let zone = value("X-MAILCOLLECT-TZID").unwrap_or(fallback);
    let start_property = values.get("DTSTART").copied();
    let end_property = values
        .get(if kind == Kind::Event { "DTEND" } else { "DUE" })
        .copied();
    let has_time = start_property.is_some();
    let (a, start, display) = match start_property {
        Some((params, value)) => stamp(value, params, zone)?,
        None if cancel => (true, "1970-01-01".to_owned(), "UTC".to_owned()),
        None => return Err(Invalid),
    };
    let end = match end_property {
        Some((params, value)) => {
            let (b, end, _) = stamp(value, params, &display)?;
            if a != b {
                return Err(Invalid);
            }
            end
        }
        None if a => time::date(&start)
            .map_err(|_| Invalid)?
            .tomorrow()
            .map_err(|_| Invalid)?
            .to_string(),
        None if cancel => time::plus_zero(
            time::absolute(&start)
                .map_err(|_| Invalid)?
                .checked_add(SignedDuration::from_hours(1))
                .map_err(|_| Invalid)?,
        ),
        None => return Err(Invalid),
    };
    let recurrence = match value("RRULE").map(|value| rule(value, a)) {
        Some(Ok(value)) => Some(value),
        Some(Err(_)) if invite => {
            actionable = false;
            None
        }
        Some(Err(error)) => return Err(error),
        None => None,
    };
    let input = time::normalize(CalendarInput {
        kind,
        title: unescape(value("SUMMARY").unwrap_or("Meeting"))?,
        description: value("DESCRIPTION").map(unescape).transpose()?,
        location: value("LOCATION").map(unescape).transpose()?,
        time: CalendarTime {
            all_day: a,
            start,
            end,
            timezone: display,
        },
        recurrence,
        reminder_minutes: reminder,
        completed: (kind == Kind::Task)
            .then(|| value("STATUS").is_some_and(|v| v.eq_ignore_ascii_case("COMPLETED"))),
    })
    .map_err(|_| Invalid)?;
    Ok(Component {
        uid,
        input,
        organizer,
        sequence,
        actionable,
        has_time,
    })
}

fn alarm_minutes(value: &str) -> Result<u32, Invalid> {
    let (digits, multiplier) =
        if let Some(v) = value.strip_prefix("PT").and_then(|v| v.strip_suffix('M')) {
            (v, 1)
        } else if let Some(v) = value.strip_prefix("PT").and_then(|v| v.strip_suffix('H')) {
            (v, 60)
        } else if let Some(v) = value.strip_prefix('P').and_then(|v| v.strip_suffix('D')) {
            (v, 1440)
        } else {
            return Err(Invalid);
        };
    digits
        .parse::<u32>()
        .ok()
        .and_then(|v| v.checked_mul(multiplier))
        .ok_or(Invalid)
}

fn property(line: &str) -> Result<(&str, &str), Invalid> {
    let mut quoted = false;
    for (index, character) in line.char_indices() {
        if character == '"' {
            quoted = !quoted;
        } else if character == ':' && !quoted {
            return line.get(..index).zip(line.get(index + 1..)).ok_or(Invalid);
        }
    }
    Err(Invalid)
}

fn stamp(value: &str, params: &str, fallback: &str) -> Result<(bool, String, String), Invalid> {
    let mut zone = fallback;
    let mut all_day = false;
    for parameter in params.split(';').filter(|v| !v.is_empty()) {
        let (name, text) = parameter.split_once('=').ok_or(Invalid)?;
        if name.eq_ignore_ascii_case("TZID") {
            zone = text.trim_matches('"');
        } else if name.eq_ignore_ascii_case("VALUE") {
            all_day = text.eq_ignore_ascii_case("DATE");
            if !all_day && !text.eq_ignore_ascii_case("DATE-TIME") {
                return Err(Invalid);
            }
        } else {
            return Err(Invalid);
        }
    }
    let tz = time::timezone(zone).map_err(|_| Invalid)?;
    if all_day || (value.len() == 8 && !value.contains('T')) {
        let day = Date::strptime("%Y%m%d", value).map_err(|_| Invalid)?;
        if day.strftime("%Y%m%d").to_string() != value {
            return Err(Invalid);
        }
        return Ok((true, day.to_string(), zone.to_owned()));
    }
    let utc = value.strip_suffix('Z');
    let point =
        DateTime::strptime("%Y%m%dT%H%M%S%.f", utc.unwrap_or(value)).map_err(|_| Invalid)?;
    let time = if utc.is_some() {
        TimeZone::UTC.to_timestamp(point).map_err(|_| Invalid)?
    } else {
        time::local(&tz, point).map_err(|_| Invalid)?
    };
    let display = if utc.is_some() && params.is_empty() && fallback.is_empty() {
        "UTC"
    } else {
        zone
    };
    Ok((false, time::utc(time), display.to_owned()))
}

fn rule(value: &str, all_day: bool) -> Result<Repeat, Invalid> {
    let mut fields = BTreeMap::new();
    for field in value.split(';') {
        let (name, value) = field.split_once('=').ok_or(Invalid)?;
        if fields.insert(name.to_ascii_uppercase(), value).is_some() {
            return Err(Invalid);
        }
    }
    let freq = fields.remove("FREQ").ok_or(Invalid)?;
    let count = fields
        .remove("COUNT")
        .map(|v| v.parse::<u32>().map_err(|_| Invalid))
        .transpose()?;
    let until = fields
        .remove("UNTIL")
        .map(|v| {
            let (variant, stamp, _) = stamp(v, "", "UTC")?;
            if variant != all_day {
                return Err(Invalid);
            }
            Ok(stamp)
        })
        .transpose()?;
    let by_day = fields
        .remove("BYDAY")
        .map_or_else(Vec::new, |v| v.split(',').collect());
    if !fields.is_empty() {
        return Err(Invalid);
    }
    serde_json::from_value(serde_json::json!({"freq":freq.to_ascii_uppercase(),"count":count,"until":until,"byDay":by_day})).map_err(|_|Invalid)
}

fn unescape(value: &str) -> Result<String, Invalid> {
    let mut chars = value.chars();
    let mut text = String::new();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        text.push(match chars.next() {
            Some('n' | 'N') => '\n',
            Some(c @ ('\\' | ',' | ';')) => c,
            _ => return Err(Invalid),
        });
    }
    Ok(text)
}
