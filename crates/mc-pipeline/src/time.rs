//! Chinese/English time-phrase resolution for extracted tasks (AC-M1-16, C3).
//!
//! The model only ever returns the *verbatim* `timePhrase`; every date
//! calculation happens here, deterministically, against two anchors:
//!
//! * the mail's RFC 5322 `Date` header, already normalised to UTC by ingest
//!   (the reference instant), and
//! * the user's IANA timezone from the profile.
//!
//! Rust has no `chrono-node` equivalent, so the phrase grammar is a small,
//! testable rule table: relative days (`明天`, `tomorrow`), weekdays and
//! week/month/year boundaries (`下周一`, `月底`, `next Friday`), day/month
//! offsets (`三天后`, `in 3 days`), ranges (`下周一至周三`, `Mon to Wed`) and
//! explicit clocks (`18:00`, `下午3点`, `5pm`). The reference implementation is
//! `packages/core/src/pipeline/time.ts`; this module keeps its confidence
//! levels and its business clock hints (`下班前` = 18:00, `EOD` = 18:00, ...).
//!
//! The result maps onto [`TaskTime`]: the contract's single `resolvedUtc` is
//! `dueAt` for one resolved instant, while an explicit range fills
//! `windowStart`/`windowEnd` instead (an inclusive end day, so the window ends
//! at 23:59:59.999 local when the phrase has no clock).
//!
//! DST and boundaries follow the C3 date rules: every wall-clock value is cut
//! in the profile zone; a nonexistent local time resolves to the first valid
//! instant at or after it, and an ambiguous one to the earlier offset. A
//! phrase that matches no rule keeps its text and resolves to no date with
//! confidence 0 — it is never guessed. A malformed `Date` header does the same
//! (no anchor, no date). An invalid non-empty timezone is an error rather than
//! a silent fall back to the server zone (the reference implementation throws
//! there too); an absent timezone follows C3 and falls back to the system zone,
//! which the caller can see in `TaskTime.timezone`.
//!
//! **Deliberate deviation from the reference:** a month/day without a year
//! (`3月5日`, `March 5`) resolves to its next occurrence on or after the
//! reference day, so a deadline cannot silently land in the past. `chrono-node`
//! keeps the reference year instead; this is pinned by
//! `month_day_without_a_year_is_the_next_occurrence`.

use chrono::{
    DateTime, Datelike, LocalResult, NaiveDate, SecondsFormat, TimeDelta, TimeZone, Utc, Weekday,
};
use mc_rules::date::{ResolvedTimezone, TimezoneSource, resolve_timezone};
use mc_shared::domain::{TaskKind, TaskTime};

/// Everything [`resolve_task_time`] needs to turn one phrase into a [`TaskTime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolveTimeInput<'a> {
    /// The verbatim phrase the model reported; `None`/blank means "no time".
    pub phrase: Option<&'a str>,
    /// The task kind the model reported.
    pub kind: TaskKind,
    /// The mail `Date` header as RFC 3339 (ingest normalises it to UTC).
    pub reference_date: &'a str,
    /// The profile's IANA timezone.
    pub timezone: &'a str,
}

/// Why a phrase cannot be resolved at all.
///
/// A phrase that merely matches no rule is not an error: it degrades to a
/// [`TaskTime`] with no date and confidence 0, keeping the verbatim text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimeResolveError {
    /// The profile carries a timezone that is not a valid IANA name.
    #[error("无效的 IANA 时区：{timezone}")]
    InvalidTimezone {
        /// The rejected value.
        timezone: String,
    },
}

/// Resolves a task's `timePhrase` into a wire [`TaskTime`].
///
/// # Errors
///
/// Returns [`TimeResolveError::InvalidTimezone`] when the profile timezone is
/// non-empty but not a valid IANA name. An absent/blank profile timezone
/// follows C3 and falls back to the system zone (visible in the result).
#[must_use = "the resolved time must be stored or reported"]
pub fn resolve_task_time(input: ResolveTimeInput<'_>) -> Result<TaskTime, TimeResolveError> {
    let resolved = resolve_zone(input.timezone)?;
    let zone = resolved.timezone;
    let zone_name = zone.name().to_owned();

    let raw_phrase = input.phrase.unwrap_or_default().trim();
    let phrase = (!raw_phrase.is_empty()).then(|| raw_phrase.to_owned());
    let blank = blank_time(phrase.clone(), zone_name.clone());
    if raw_phrase.is_empty() {
        return Ok(blank);
    }

    let Some(reference) = parse_reference(input.reference_date) else {
        return Ok(blank);
    };
    let today = reference.with_timezone(&zone).date_naive();
    let text = fold_phrase(raw_phrase);
    let clock = parse_clock(&text);
    let hint = clock_hint(&text);
    // A clock without a date ("下午3点", "3pm", "中午") is anchored to the
    // reference day: the mail's own Date header is the documented anchor.
    let spec = match (parse_date(&text, today), clock) {
        (Some(spec), _) => spec,
        (None, Some(_)) => DateSpec {
            start: today,
            end: None,
        },
        (None, None) => return Ok(blank),
    };

    if let Some(end_date) = spec.end {
        let (Some(start), Some(end)) = (
            range_start(spec.start, clock, &zone),
            range_end(end_date, clock, &zone),
        ) else {
            return Ok(blank);
        };
        let confidence = if clock.is_some() { 0.85 } else { 0.75 };
        return Ok(TaskTime {
            phrase: phrase.clone(),
            due_at: None,
            window_start: Some(iso(start)),
            window_end: Some(iso(end)),
            timezone: zone_name,
            confidence,
        });
    }

    let due = if let Some((hour, minute)) = clock {
        wall_to_utc(spec.start, hour, minute, 0, 0, &zone)
    } else if input.kind == TaskKind::Deadline {
        match hint {
            Some((hour, minute)) => wall_to_utc(spec.start, hour, minute, 0, 0, &zone),
            None => end_of_day(spec.start, &zone),
        }
    } else {
        // The reference resolves a bare date to local noon unless a deadline
        // (or an explicit clock) says otherwise; keep that convention.
        wall_to_utc(spec.start, 12, 0, 0, 0, &zone)
    };
    let Some(due) = due else {
        return Ok(blank);
    };
    let confidence = if clock.is_some() {
        0.9
    } else if input.kind == TaskKind::Deadline && hint.is_some() {
        0.65
    } else {
        0.7
    };
    Ok(TaskTime {
        phrase,
        due_at: Some(iso(due)),
        window_start: None,
        window_end: None,
        timezone: zone_name,
        confidence,
    })
}

/// A task with no resolvable date: the phrase is kept, every date is `None`,
/// and confidence 0 marks it as unresolved.
fn blank_time(phrase: Option<String>, timezone: String) -> TaskTime {
    TaskTime {
        phrase,
        due_at: None,
        window_start: None,
        window_end: None,
        timezone,
        confidence: 0.0,
    }
}

/// The zone a phrase is resolved in.
fn resolve_zone(timezone: &str) -> Result<ResolvedTimezone, TimeResolveError> {
    let trimmed = timezone.trim();
    if trimmed.is_empty() {
        return Ok(resolve_timezone(None));
    }
    let resolved = resolve_timezone(Some(trimmed));
    if resolved.source == TimezoneSource::Profile {
        Ok(resolved)
    } else {
        Err(TimeResolveError::InvalidTimezone {
            timezone: trimmed.to_owned(),
        })
    }
}

/// Parses the mail `Date` header (RFC 3339) as a UTC instant.
fn parse_reference(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

/* ------------------------------ date resolution ----------------------------- */

/// A resolved day or inclusive day range, before clock/boundary mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DateSpec {
    /// First day (or the only day).
    start: NaiveDate,
    /// Last day of an explicit range, inclusive.
    end: Option<NaiveDate>,
}

/// Resolves the phrase's date expression, if it has one.
fn parse_date(text: &str, today: NaiveDate) -> Option<DateSpec> {
    if let Some(spec) = parse_weekend(text, today) {
        return Some(spec);
    }
    if let Some(spec) = parse_month_end(text, today) {
        return Some(spec);
    }
    if let Some(spec) = parse_year_end(text, today) {
        return Some(spec);
    }
    if let Some(spec) = parse_within(text, today) {
        return Some(spec);
    }
    if let Some((start, end)) = parse_range(text, today) {
        return Some(DateSpec {
            start,
            end: Some(end),
        });
    }
    // A single expression must win over the bare "next week"/"next month"
    // ranges, otherwise 本周五 would degrade to the whole week.
    if let Some(start) = parse_single(text, today, None) {
        return Some(DateSpec { start, end: None });
    }
    if let Some(spec) = parse_week_range(text, today) {
        return Some(spec);
    }
    parse_month_range(text, today)
}

/// Splits an explicit range (`至`, `到`, `~`, `to`, `through`, `until`).
fn parse_range(text: &str, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    for separator in [
        "至",
        "到",
        "~",
        "—",
        "–",
        " through ",
        " until ",
        " til ",
        " to ",
    ] {
        let Some((left, right)) = text.split_once(separator) else {
            continue;
        };
        let Some(start) = parse_single(left, today, None) else {
            continue;
        };
        let Some(end) = parse_single(right, today, Some(start)) else {
            continue;
        };
        if end >= start {
            return Some((start, end));
        }
    }
    // ASCII hyphen: scan every occurrence so the hyphens inside an ISO date
    // (`2026-11-10`) are not mistaken for the separator; only a split whose
    // two sides both parse as dates is accepted.
    for (offset, _) in text
        .char_indices()
        .filter(|(_, character)| *character == '-')
    {
        let (left, right) = (&text[..offset], &text[offset + 1..]);
        let Some(start) = parse_single(left, today, None) else {
            continue;
        };
        let Some(end) = parse_single(right, today, Some(start)) else {
            continue;
        };
        if end >= start {
            return Some((start, end));
        }
    }
    None
}

/// Resolves one date expression. `anchor` is the range's first day: a bare
/// weekday or day-of-month on the right side is read in the anchor's context.
fn parse_single(text: &str, today: NaiveDate, anchor: Option<NaiveDate>) -> Option<NaiveDate> {
    if let Some(date) = parse_absolute(text, today) {
        return Some(date);
    }
    if let Some(date) = parse_relative_day(text, today) {
        return Some(date);
    }
    if let Some(date) = parse_relative_offset(text, today) {
        return Some(date);
    }
    if let Some(date) = parse_weekday(text, today, anchor) {
        return Some(date);
    }
    parse_bare_day(text, today, anchor)
}

/// Absolute dates: ISO, Chinese `YYYY年M月D日`, `M月D日`, English `March 5`.
fn parse_absolute(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    if let Some(date) = parse_iso_date(text) {
        return Some(date);
    }
    if let Some(date) = parse_chinese_full_date(text) {
        return Some(date);
    }
    if let Some(date) = parse_chinese_month_day(text, today) {
        return Some(date);
    }
    parse_english_month_day(text, today)
}

fn parse_iso_date(text: &str) -> Option<NaiveDate> {
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        let Some((year, after_year)) = digits_at(&chars, index, 4) else {
            continue;
        };
        if after_year - index != 4 || chars.get(after_year).copied() != Some('-') {
            continue;
        }
        let Some((month, after_month)) = digits_at(&chars, after_year + 1, 2) else {
            continue;
        };
        if chars.get(after_month).copied() != Some('-') {
            continue;
        }
        let Some((day, _)) = digits_at(&chars, after_month + 1, 2) else {
            continue;
        };
        if let Some(date) = i32::try_from(year)
            .ok()
            .and_then(|year| to_date(year, month, day))
        {
            return Some(date);
        }
    }
    None
}

fn parse_chinese_full_date(text: &str) -> Option<NaiveDate> {
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        if chars[index] != '年' {
            continue;
        }
        let Some((year, start)) = digits_before(&chars, index, 4) else {
            continue;
        };
        if index - start != 4 {
            continue;
        }
        let Some((month, after_month)) = digits_at(&chars, index + 1, 2) else {
            continue;
        };
        if chars.get(after_month).copied() != Some('月') {
            continue;
        }
        let Some((day, after_day)) = digits_at(&chars, after_month + 1, 2) else {
            continue;
        };
        if !matches!(chars.get(after_day).copied(), Some('日') | Some('号')) {
            continue;
        }
        if let Some(date) = i32::try_from(year)
            .ok()
            .and_then(|year| to_date(year, month, day))
        {
            return Some(date);
        }
    }
    None
}

fn parse_chinese_month_day(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        if chars[index] != '月' {
            continue;
        }
        let Some((month, _)) = digits_before(&chars, index, 2) else {
            continue;
        };
        let Some((day, after_day)) = digits_at(&chars, index + 1, 2) else {
            continue;
        };
        if !matches!(chars.get(after_day).copied(), Some('日') | Some('号')) {
            continue;
        }
        if let Some(date) = month_day_in_year(today, month, day) {
            return Some(date);
        }
    }
    None
}

fn parse_english_month_day(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    let words = words(text);
    for (index, word) in words.iter().enumerate() {
        let Some(month) = month_number(word) else {
            continue;
        };
        let mut day_index = index + 1;
        if words.get(day_index).copied() == Some("of") {
            day_index += 1;
        }
        if let Some(day) = words.get(day_index).and_then(|word| day_number(word)) {
            let year = words.get(day_index + 1).and_then(|word| year_number(word));
            if let Some(date) = month_day_with_optional_year(today, month, day, year) {
                return Some(date);
            }
        }
        if index >= 2
            && words.get(index - 1).copied() == Some("of")
            && let Some(day) = words.get(index - 2).and_then(|word| day_number(word))
            && let Some(date) = month_day_in_year(today, month, day)
        {
            return Some(date);
        }
    }
    None
}

/// Relative day words (`今天`, `明天`, `tomorrow`, ...).
fn parse_relative_day(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    const CHINESE: &[(&str, i64)] = &[
        ("大后天", 3),
        ("大前天", -3),
        ("后天", 2),
        ("前天", -2),
        ("明天", 1),
        ("明日", 1),
        ("明早", 1),
        ("明晚", 1),
        ("今天", 0),
        ("今日", 0),
        ("今晚", 0),
        ("本日", 0),
        ("昨天", -1),
        ("昨日", -1),
    ];
    for (needle, offset) in CHINESE {
        if text.contains(needle) {
            return add_days(today, *offset);
        }
    }
    let words = words(text);
    if contains_words(&words, &["day", "after", "tomorrow"]) {
        return add_days(today, 2);
    }
    for (needle, offset) in [
        ("tomorrow", 1),
        ("today", 0),
        ("tonight", 0),
        ("yesterday", -1),
    ] {
        if words.contains(&needle) {
            return add_days(today, offset);
        }
    }
    None
}

/// English day/week/month offsets (`in 3 days`, `3 weeks from now`).
fn english_offset(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    let words = words(text);
    for (index, word) in words.iter().enumerate() {
        let (count, unit_index) = if *word == "in" {
            let Some(count) = words.get(index + 1).and_then(|word| english_count(word)) else {
                continue;
            };
            (count, index + 2)
        } else {
            let Some(count) = english_count(word) else {
                continue;
            };
            let unit_index = index + 1;
            let following = words.get(unit_index + 1).copied();
            let is_later = following == Some("later")
                || (following == Some("from") && words.get(unit_index + 2).copied() == Some("now"));
            if !is_later {
                continue;
            }
            (count, unit_index)
        };
        match words.get(unit_index).copied() {
            Some("day" | "days") => return add_days(today, count),
            Some("week" | "weeks") => return add_days(today, count * 7),
            Some("month" | "months") => return add_months(today, i32::try_from(count).ok()?),
            _ => {}
        }
    }
    None
}

/// Relative offsets (`三天后`, `两周后`, `3 months later`, `in 3 days`).
fn parse_relative_offset(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    if let Some(date) = english_offset(text, today) {
        return Some(date);
    }
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        match chars[index] {
            '天' => {
                let Some(count) = number_before(&chars, index) else {
                    continue;
                };
                if later_suffix(&chars, index + 1) {
                    return add_days(today, i64::from(count));
                }
            }
            '周' => {
                let Some(count) = number_before(&chars, index) else {
                    continue;
                };
                if later_suffix(&chars, index + 1) {
                    return add_days(today, i64::from(count) * 7);
                }
            }
            '月' => {
                let number_end = if chars.get(index.wrapping_sub(1)).copied() == Some('个') {
                    index - 1
                } else {
                    index
                };
                let Some(count) = number_before(&chars, number_end) else {
                    continue;
                };
                if later_suffix(&chars, index + 1) {
                    return add_months(today, i32::try_from(count).ok()?);
                }
            }
            _ => {}
        }
    }
    None
}

/// Weekdays (`周五`, `下周一`, `Friday`, `next Friday`) with their modifiers.
fn parse_weekday(text: &str, today: NaiveDate, anchor: Option<NaiveDate>) -> Option<NaiveDate> {
    if let Some(date) = parse_chinese_weekday(text, today, anchor) {
        return Some(date);
    }
    parse_english_weekday(text, today, anchor)
}

fn parse_chinese_weekday(
    text: &str,
    today: NaiveDate,
    anchor: Option<NaiveDate>,
) -> Option<NaiveDate> {
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        let day_index = if chars[index] == '周' {
            index + 1
        } else if (chars.get(index).copied() == Some('星')
            && chars.get(index + 1).copied() == Some('期'))
            || (chars.get(index).copied() == Some('礼')
                && chars.get(index + 1).copied() == Some('拜'))
        {
            index + 2
        } else {
            continue;
        };
        let Some(weekday) = chars.get(day_index).copied().and_then(weekday_char) else {
            continue;
        };
        let modifier = if index >= 2
            && chars.get(index - 1).copied() == Some('下')
            && chars.get(index - 2).copied() == Some('下')
        {
            WeekModifier::NextNext
        } else if index >= 1 && chars.get(index - 1).copied() == Some('下') {
            WeekModifier::Next
        } else if index >= 1 && chars.get(index - 1).copied() == Some('上') {
            WeekModifier::Last
        } else if index >= 1 && matches!(chars.get(index - 1).copied(), Some('本' | '这')) {
            WeekModifier::This
        } else {
            WeekModifier::Bare
        };
        return resolve_weekday(weekday, modifier, today, anchor);
    }
    None
}

fn parse_english_weekday(
    text: &str,
    today: NaiveDate,
    anchor: Option<NaiveDate>,
) -> Option<NaiveDate> {
    let words = words(text);
    for (index, word) in words.iter().enumerate() {
        let Some(weekday) = english_weekday(word) else {
            continue;
        };
        let modifier = match index
            .checked_sub(1)
            .and_then(|previous| words.get(previous))
        {
            Some(&"next") => WeekModifier::Next,
            Some(&"this" | &"coming") => WeekModifier::This,
            Some(&"last") => WeekModifier::Last,
            _ => WeekModifier::Bare,
        };
        return resolve_weekday(weekday, modifier, today, anchor);
    }
    None
}

/// The weekday offset a phrase carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WeekModifier {
    /// Next occurrence on or after today.
    Bare,
    /// The current Monday-based week (may be past).
    This,
    /// The next Monday-based week.
    Next,
    /// The week after that.
    NextNext,
    /// The previous Monday-based week.
    Last,
}

fn resolve_weekday(
    weekday: Weekday,
    modifier: WeekModifier,
    today: NaiveDate,
    anchor: Option<NaiveDate>,
) -> Option<NaiveDate> {
    let offset = i64::from(weekday.num_days_from_monday());
    if let Some(anchor) = anchor {
        let week = week_start(anchor)?;
        let candidate = add_days(week, offset)?;
        return if candidate < anchor {
            add_days(candidate, 7)
        } else {
            Some(candidate)
        };
    }
    let start = week_start(today)?;
    match modifier {
        WeekModifier::Bare => {
            let days = (offset - i64::from(today.weekday().num_days_from_monday())).rem_euclid(7);
            add_days(today, days)
        }
        WeekModifier::This => add_days(start, offset),
        WeekModifier::Next => add_days(start, 7 + offset),
        WeekModifier::NextNext => add_days(start, 14 + offset),
        WeekModifier::Last => add_days(start, offset - 7),
    }
}

/// A Sunday-inclusive weekend (`周末`, `本周末`, `next weekend`).
fn parse_weekend(text: &str, today: NaiveDate) -> Option<DateSpec> {
    let chars: Vec<char> = text.chars().collect();
    if let Some(index) = chars
        .windows(2)
        .position(|window| window[0] == '周' && window[1] == '末')
    {
        let weeks = match chars.get(index.wrapping_sub(1)).copied() {
            Some('下') => 1,
            Some('上') => -1,
            _ => 0,
        };
        return weekend_of(today, weeks);
    }
    let words = words(text);
    if let Some(index) = words.iter().position(|word| *word == "weekend") {
        let weeks = match index
            .checked_sub(1)
            .and_then(|previous| words.get(previous))
        {
            Some(&"next") => 1,
            Some(&"last") => -1,
            _ => 0,
        };
        return weekend_of(today, weeks);
    }
    None
}

fn weekend_of(today: NaiveDate, weeks: i64) -> Option<DateSpec> {
    let start = add_days(week_start(today)?, weeks * 7 + 5)?;
    Some(DateSpec {
        start,
        end: Some(add_days(start, 1)?),
    })
}

/// The last day of a month: `月底`, `11月底`, `end of month`, `end of March`.
fn parse_month_end(text: &str, today: NaiveDate) -> Option<DateSpec> {
    if let Some(date) = english_month_end(text, today) {
        return Some(DateSpec {
            start: date,
            end: None,
        });
    }
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        if chars[index] != '月'
            || !matches!(
                chars.get(index + 1).copied(),
                Some('底') | Some('末') | Some('尾')
            )
        {
            continue;
        }
        if let Some((month, _)) = digits_before(&chars, index, 2)
            && (1..=12).contains(&month)
        {
            // The end of that month, in the next year only once it has
            // already passed.
            let this_year = last_day_of_month(today.year(), month)?;
            let end = if this_year < today {
                last_day_of_month(today.year().checked_add(1)?, month)?
            } else {
                this_year
            };
            return Some(DateSpec {
                start: end,
                end: None,
            });
        }
        let months = if text.contains("下下月") {
            2
        } else if text.contains("下个月") || text.contains("下月") {
            1
        } else if text.contains("上个月") || text.contains("上月") {
            -1
        } else {
            0
        };
        let base = add_months(today, months)?;
        return Some(DateSpec {
            start: last_day_of(base)?,
            end: None,
        });
    }
    None
}

fn english_month_end(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    let words = words(text);
    for (index, word) in words.iter().enumerate() {
        if *word == "month" && words.get(index + 1).copied() == Some("end") {
            let months = month_offset(&words, index);
            return last_day_of(add_months(today, months)?);
        }
        if *word != "end" || words.get(index + 1).copied() != Some("of") {
            continue;
        }
        let mut cursor = index + 2;
        if words.get(cursor).copied() == Some("the") {
            cursor += 1;
        }
        if words.get(cursor).copied() == Some("month") {
            let months = month_offset(&words, cursor);
            return last_day_of(add_months(today, months)?);
        }
        if let Some(month) = words.get(cursor).and_then(|word| month_number(word)) {
            return month_day_in_year(today, month, 1).and_then(last_day_of);
        }
    }
    None
}

fn month_offset(words: &[&str], month_index: usize) -> i32 {
    match month_index
        .checked_sub(1)
        .and_then(|previous| words.get(previous))
    {
        Some(&"next") => 1,
        Some(&"last") => -1,
        _ => 0,
    }
}

/// The last day of a year: `年底`, `end of year`.
fn parse_year_end(text: &str, today: NaiveDate) -> Option<DateSpec> {
    let matched = ["年底", "年末", "岁末"]
        .iter()
        .any(|needle| text.contains(needle))
        || ["end of year", "end of the year", "year end", "year-end"]
            .iter()
            .any(|needle| text.contains(needle));
    if !matched {
        return None;
    }
    let year = if text.contains("明年") || text.contains("next year") {
        today.year().checked_add(1)?
    } else {
        today.year()
    };
    Some(DateSpec {
        start: NaiveDate::from_ymd_opt(year, 12, 31)?,
        end: None,
    })
}

/// A "within N days/weeks/months" window (`三天内`, `within 5 days`).
fn parse_within(text: &str, today: NaiveDate) -> Option<DateSpec> {
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        let (factor, unit_end) = match chars[index] {
            '天' => (1i64, index + 1),
            '周' => (7, index + 1),
            '星' if chars.get(index + 1).copied() == Some('期') => (7, index + 2),
            '礼' if chars.get(index + 1).copied() == Some('拜') => (7, index + 2),
            _ => continue,
        };
        let Some(count) = number_before(&chars, index) else {
            continue;
        };
        if within_suffix(&chars, unit_end) {
            let end = add_days(today, i64::from(count) * factor - 1)?;
            return Some(DateSpec {
                start: today,
                end: Some(end),
            });
        }
    }
    let words = words(text);
    for index in 0..words.len() {
        let (count_index, unit_index) = if words[index] == "within"
            || (words[index] == "next"
                && words
                    .get(index + 1)
                    .is_some_and(|word| word.parse::<u32>().is_ok()))
        {
            (index + 1, index + 2)
        } else if words[index] == "in"
            && words.get(index + 1).copied() == Some("the")
            && words.get(index + 2).copied() == Some("next")
        {
            (index + 3, index + 4)
        } else {
            continue;
        };
        let Some(count) = words.get(count_index).copied().and_then(english_count) else {
            continue;
        };
        let Some(unit) = words.get(unit_index).copied() else {
            continue;
        };
        let days = match unit {
            "day" | "days" => Some(count),
            "week" | "weeks" => Some(count * 7),
            _ => None,
        };
        if let Some(days) = days {
            let end = add_days(today, days - 1)?;
            return Some(DateSpec {
                start: today,
                end: Some(end),
            });
        }
        if matches!(unit, "month" | "months") {
            let first = add_months(today, i32::try_from(count).ok()?)?;
            let end = add_days(first, -1)?;
            return Some(DateSpec {
                start: today,
                end: Some(end),
            });
        }
    }
    None
}

/// A whole Monday-based week (`下周`, `next week`).
fn parse_week_range(text: &str, today: NaiveDate) -> Option<DateSpec> {
    let weeks = if text.contains("下下周") {
        2
    } else if text.contains("下周") {
        1
    } else if text.contains("上周") {
        -1
    } else if text.contains("本周") || text.contains("这周") {
        0
    } else {
        let words = words(text);
        if contains_words(&words, &["next", "week"]) {
            1
        } else if contains_words(&words, &["last", "week"]) {
            -1
        } else if contains_words(&words, &["this", "week"]) {
            0
        } else {
            return None;
        }
    };
    let start = add_days(week_start(today)?, weeks * 7)?;
    Some(DateSpec {
        start,
        end: Some(add_days(start, 6)?),
    })
}

/// A whole calendar month (`本月`, `next month`).
fn parse_month_range(text: &str, today: NaiveDate) -> Option<DateSpec> {
    let months = if text.contains("下个月") || text.contains("下月") {
        1
    } else if text.contains("上个月") || text.contains("上月") {
        -1
    } else if text.contains("本月") || text.contains("这个月") || text.contains("这月") {
        0
    } else {
        let words = words(text);
        if contains_words(&words, &["next", "month"]) {
            1
        } else if contains_words(&words, &["last", "month"]) {
            -1
        } else if contains_words(&words, &["this", "month"]) {
            0
        } else {
            return None;
        }
    };
    let base = add_months(today, months)?;
    Some(DateSpec {
        start: NaiveDate::from_ymd_opt(base.year(), base.month(), 1)?,
        end: Some(last_day_of(base)?),
    })
}

/// A bare day of the month (`8日`, `8号`) read in the anchor/today context.
fn parse_bare_day(text: &str, today: NaiveDate, anchor: Option<NaiveDate>) -> Option<NaiveDate> {
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        if !matches!(chars[index], '日' | '号') {
            continue;
        }
        let Some((day, _)) = digits_before(&chars, index, 2) else {
            continue;
        };
        if let Some(base) = anchor {
            let Some(this_month) = to_date(base.year(), base.month(), day) else {
                continue;
            };
            if this_month >= base {
                return Some(this_month);
            }
            let next = add_months(base, 1)?;
            return to_date(next.year(), next.month(), day);
        }
        if let Some(months) = month_prefix(text) {
            // An explicit 下月/上月/本月 wins even when the day already passed.
            let base = add_months(today, months)?;
            return to_date(base.year(), base.month(), day);
        }
        let Some(this_month) = to_date(today.year(), today.month(), day) else {
            continue;
        };
        if this_month >= today {
            return Some(this_month);
        }
        let next = add_months(today, 1)?;
        return to_date(next.year(), next.month(), day);
    }
    None
}

/// The month shift a bare day carries (`下月5号` = next month's 5th). `None`
/// means no prefix, which allows the day to roll to the next occurrence.
fn month_prefix(text: &str) -> Option<i32> {
    if text.contains("下下月") {
        Some(2)
    } else if text.contains("下个月") || text.contains("下月") {
        Some(1)
    } else if text.contains("上个月") || text.contains("上月") {
        Some(-1)
    } else if text.contains("本月") || text.contains("这个月") || text.contains("这月") {
        Some(0)
    } else {
        None
    }
}

/* ------------------------------- clock parsing ------------------------------ */

/// The explicit wall-clock time a phrase carries, local to the profile zone.
fn parse_clock(text: &str) -> Option<(u32, u32)> {
    let chars: Vec<char> = text.chars().collect();
    for index in 0..chars.len() {
        let Some((hour, after_hour)) = digits_at(&chars, index, 2) else {
            continue;
        };
        if chars.get(after_hour).copied() != Some(':') {
            continue;
        }
        let Some((minute, after_minute)) = digits_at(&chars, after_hour + 1, 2) else {
            continue;
        };
        if hour >= 24 || minute >= 60 {
            continue;
        }
        let hour = hour_with_prefix(&chars, index, hour);
        let hour = hour_with_suffix(&chars, after_minute, hour);
        return Some((hour, minute));
    }
    for index in 0..chars.len() {
        if !matches!(chars[index], '点' | '时') {
            continue;
        }
        // `晚上 8 点`: the unit may be separated from its number by spaces.
        let mut unit = index;
        while unit > 0
            && chars
                .get(unit - 1)
                .is_some_and(|character| character.is_whitespace())
        {
            unit -= 1;
        }
        let Some((hour, start)) = number_before_with_start(&chars, unit) else {
            continue;
        };
        let mut minute = 0;
        if chars.get(index + 1).copied() == Some('半') {
            minute = 30;
        } else if let Some((minutes, _)) = digits_at(&chars, index + 1, 2) {
            minute = minutes;
        } else {
            // 三点十分 / 三点二十五分: a Chinese numeral before 分.
            let mut cursor = index + 1;
            while cursor < chars.len() && is_chinese_digit(chars[cursor]) {
                cursor += 1;
            }
            if cursor > index + 1 && chars.get(cursor).copied() == Some('分') {
                minute = chinese_number(&chars[index + 1..cursor]).unwrap_or(0);
            }
        }
        if hour >= 24 || minute >= 60 {
            continue;
        }
        let hour = hour_with_prefix(&chars, start, hour);
        return Some((hour, minute));
    }
    for index in 0..chars.len() {
        let Some((hour, after_hour)) = digits_at(&chars, index, 2) else {
            continue;
        };
        let Some(hour) = am_pm(&chars, after_hour, hour) else {
            continue;
        };
        return Some((hour, 0));
    }
    if text.contains("中午") && !text.contains("中午前") && !text.contains("午饭前") {
        return Some((12, 0));
    }
    if text.contains("正午") {
        return Some((12, 0));
    }
    if text.contains("午夜") || text.contains("半夜") {
        return Some((0, 0));
    }
    let words = words(text);
    if words.contains(&"noon") || words.contains(&"midday") {
        return Some((12, 0));
    }
    if words.contains(&"midnight") {
        return Some((0, 0));
    }
    None
}

fn am_pm(chars: &[char], mut index: usize, hour: u32) -> Option<u32> {
    while chars
        .get(index)
        .is_some_and(|character| character.is_whitespace())
    {
        index += 1;
    }
    let rest: String = chars[index..].iter().take(2).collect();
    if rest.starts_with("pm") {
        return Some(if hour < 12 { hour + 12 } else { hour });
    }
    if rest.starts_with("am") {
        return Some(if hour == 12 { 0 } else { hour });
    }
    None
}

fn hour_with_prefix(chars: &[char], start: usize, hour: u32) -> u32 {
    // The marker may be separated from the digits by whitespace (`下午 3点`).
    let mut end = start;
    while end > 0
        && chars
            .get(end - 1)
            .is_some_and(|character| character.is_whitespace())
    {
        end -= 1;
    }
    let begin = end.saturating_sub(2);
    let prefix: String = chars[begin..end].iter().collect();
    // `晚` covers 今晚/明晚/周五晚/晚上/傍晚/晚间; 下午/午后 are the afternoon.
    if prefix.contains("下午") || prefix.contains("午后") || prefix.contains('晚') {
        return if hour < 12 { hour + 12 } else { hour };
    }
    if prefix.contains('夜') || prefix.contains("凌晨") {
        // 夜/凌晨 straddle midnight: 夜里2点 is 02:00, 夜里8点 is 20:00.
        return match hour {
            12 => 0,
            0..=5 => hour,
            6..=11 => hour + 12,
            _ => hour,
        };
    }
    if prefix.contains("中午") && hour < 12 {
        return hour + 12;
    }
    hour
}

fn hour_with_suffix(chars: &[char], index: usize, hour: u32) -> u32 {
    am_pm(chars, index, hour).unwrap_or(hour)
}

/// Business clock hints: the reference resolver's fixed wall-clock defaults.
fn clock_hint(text: &str) -> Option<(u32, u32)> {
    const CHINESE: &[(&str, u32, u32)] = &[
        ("下班之前", 18, 0),
        ("下班前", 18, 0),
        ("收工前", 18, 0),
        ("上班之前", 9, 0),
        ("上班前", 9, 0),
        ("中午前", 12, 0),
        ("午饭前", 12, 0),
    ];
    for (needle, hour, minute) in CHINESE {
        if text.contains(needle) {
            return Some((*hour, *minute));
        }
    }
    const ENGLISH: &[&str] = &[
        "end of day",
        "end of the day",
        "end of workday",
        "end of the workday",
        "end of the work day",
        "end of business",
        "close of business",
    ];
    if ENGLISH.iter().any(|needle| text.contains(needle)) {
        return Some((18, 0));
    }
    let words = words(text);
    if words.iter().any(|word| matches!(*word, "eod" | "cob")) {
        return Some((18, 0));
    }
    None
}

/* -------------------------------- zone math -------------------------------- */

/// Converts a wall-clock time in `zone` to UTC with the C3 DST rules.
///
/// A nonexistent local time (a spring-forward gap) resolves to the first valid
/// instant at or after it; an ambiguous one (a fall-back overlap) resolves to
/// the earlier offset. Both rules are the ones the C3 date boundaries use.
fn wall_to_utc<Z: TimeZone>(
    date: NaiveDate,
    hour: u32,
    minute: u32,
    second: u32,
    milli: u32,
    zone: &Z,
) -> Option<DateTime<Utc>> {
    let mut naive = date.and_hms_milli_opt(hour, minute, second, milli)?;
    for _ in 0..=24 * 60 {
        match zone.from_local_datetime(&naive) {
            LocalResult::Single(value) => return Some(value.with_timezone(&Utc)),
            LocalResult::Ambiguous(earlier, _later) => return Some(earlier.with_timezone(&Utc)),
            LocalResult::None => {
                naive = naive.checked_add_signed(TimeDelta::try_minutes(1)?)?;
            }
        }
    }
    None
}

fn start_of_day<Z: TimeZone>(date: NaiveDate, zone: &Z) -> Option<DateTime<Utc>> {
    wall_to_utc(date, 0, 0, 0, 0, zone)
}

fn end_of_day<Z: TimeZone>(date: NaiveDate, zone: &Z) -> Option<DateTime<Utc>> {
    wall_to_utc(date, 23, 59, 59, 999, zone)
}

fn range_start<Z: TimeZone>(
    date: NaiveDate,
    clock: Option<(u32, u32)>,
    zone: &Z,
) -> Option<DateTime<Utc>> {
    match clock {
        Some((hour, minute)) => wall_to_utc(date, hour, minute, 0, 0, zone),
        None => start_of_day(date, zone),
    }
}

fn range_end<Z: TimeZone>(
    date: NaiveDate,
    clock: Option<(u32, u32)>,
    zone: &Z,
) -> Option<DateTime<Utc>> {
    match clock {
        Some((hour, minute)) => wall_to_utc(date, hour, minute, 0, 0, zone),
        None => end_of_day(date, zone),
    }
}

fn iso(instant: DateTime<Utc>) -> String {
    instant.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/* --------------------------------- helpers --------------------------------- */

/// Folded phrase form: fullwidth ASCII to ASCII, `：` to `:`, lowercase.
fn fold_phrase(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for character in text.chars() {
        let mapped = match character {
            '\u{FF01}'..='\u{FF5E}' => {
                char::from_u32(u32::from(character) - 0xFEE0).unwrap_or(character)
            }
            '\u{3000}' => ' ',
            _ => character,
        };
        folded.extend(mapped.to_lowercase());
    }
    folded
}

/// Alphanumeric tokens, used for the English rules.
fn words(text: &str) -> Vec<&str> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect()
}

fn contains_words(words: &[&str], sequence: &[&str]) -> bool {
    words
        .windows(sequence.len())
        .any(|window| window == sequence)
}

fn weekday_char(character: char) -> Option<Weekday> {
    match character {
        '一' | '1' => Some(Weekday::Mon),
        '二' | '2' => Some(Weekday::Tue),
        '三' | '3' => Some(Weekday::Wed),
        '四' | '4' => Some(Weekday::Thu),
        '五' | '5' => Some(Weekday::Fri),
        '六' | '6' => Some(Weekday::Sat),
        '日' | '天' | '7' => Some(Weekday::Sun),
        _ => None,
    }
}

fn english_weekday(word: &str) -> Option<Weekday> {
    match word {
        "monday" | "mon" => Some(Weekday::Mon),
        "tuesday" | "tue" | "tues" => Some(Weekday::Tue),
        "wednesday" | "wed" => Some(Weekday::Wed),
        "thursday" | "thu" | "thur" | "thurs" => Some(Weekday::Thu),
        "friday" | "fri" => Some(Weekday::Fri),
        "saturday" | "sat" => Some(Weekday::Sat),
        "sunday" | "sun" => Some(Weekday::Sun),
        _ => None,
    }
}

fn month_number(word: &str) -> Option<u32> {
    match word {
        "january" | "jan" => Some(1),
        "february" | "feb" => Some(2),
        "march" | "mar" => Some(3),
        "april" | "apr" => Some(4),
        "may" => Some(5),
        "june" | "jun" => Some(6),
        "july" | "jul" => Some(7),
        "august" | "aug" => Some(8),
        "september" | "sep" | "sept" => Some(9),
        "october" | "oct" => Some(10),
        "november" | "nov" => Some(11),
        "december" | "dec" => Some(12),
        _ => None,
    }
}

fn day_number(word: &str) -> Option<u32> {
    let trimmed = word
        .strip_suffix("st")
        .or_else(|| word.strip_suffix("nd"))
        .or_else(|| word.strip_suffix("rd"))
        .or_else(|| word.strip_suffix("th"))
        .unwrap_or(word);
    trimmed
        .parse::<u32>()
        .ok()
        .filter(|day| (1..=31).contains(day))
}

fn year_number(word: &str) -> Option<i32> {
    word.parse::<i32>()
        .ok()
        .filter(|year| (1900..=2200).contains(year))
}

fn month_day_with_optional_year(
    today: NaiveDate,
    month: u32,
    day: u32,
    year: Option<i32>,
) -> Option<NaiveDate> {
    match year {
        Some(year) => to_date(year, month, day),
        None => month_day_in_year(today, month, day),
    }
}

/// Resolves a month/day without a year to its next occurrence on or after
/// `today` (a documented rule, not a guess).
fn month_day_in_year(today: NaiveDate, month: u32, day: u32) -> Option<NaiveDate> {
    let this_year = to_date(today.year(), month, day)?;
    if this_year >= today {
        return Some(this_year);
    }
    to_date(today.year().checked_add(1)?, month, day)
}

fn to_date(year: i32, month: u32, day: u32) -> Option<NaiveDate> {
    if !(1..=12).contains(&month) {
        return None;
    }
    NaiveDate::from_ymd_opt(year, month, day)
}

/// Reads up to `max_digits` ASCII digits at `index`; `None` when there is none.
fn digits_at(chars: &[char], index: usize, max_digits: usize) -> Option<(u32, usize)> {
    let mut value = 0u32;
    let mut count = 0usize;
    let mut cursor = index;
    while count < max_digits {
        let Some(&character) = chars.get(cursor) else {
            break;
        };
        let Some(digit) = character.to_digit(10) else {
            break;
        };
        value = value.saturating_mul(10).saturating_add(digit);
        count += 1;
        cursor += 1;
    }
    (count > 0).then_some((value, cursor))
}

/// Reads up to `max_digits` ASCII digits ending just before `index`.
fn digits_before(chars: &[char], index: usize, max_digits: usize) -> Option<(u32, usize)> {
    let mut start = index;
    while start > 0
        && index - start < max_digits
        && chars
            .get(start - 1)
            .is_some_and(|character| character.is_ascii_digit())
    {
        start -= 1;
    }
    if start == index {
        return None;
    }
    let mut value = 0u32;
    for character in &chars[start..index] {
        value = value
            .saturating_mul(10)
            .saturating_add(character.to_digit(10).unwrap_or(0));
    }
    Some((value, start))
}

/// A count before a unit: ASCII digits or a Chinese numeral (一/两/十/二十三).
fn number_before(chars: &[char], index: usize) -> Option<u32> {
    number_before_with_start(chars, index).map(|(value, _)| value)
}

/// Like [`number_before`], also returning where the number starts (needed to
/// read the period marker in front of a Chinese clock hour).
fn number_before_with_start(chars: &[char], index: usize) -> Option<(u32, usize)> {
    if let Some((value, start)) = digits_before(chars, index, 4) {
        return Some((value, start));
    }
    let mut start = index;
    while start > 0 && index - start < 3 && is_chinese_digit(*chars.get(start - 1)?) {
        start -= 1;
    }
    if start == index {
        return None;
    }
    chinese_number(&chars[start..index]).map(|value| (value, start))
}

fn is_chinese_digit(character: char) -> bool {
    matches!(
        character,
        '零' | '一' | '二' | '两' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十'
    )
}

fn chinese_number(chars: &[char]) -> Option<u32> {
    match chars {
        [ten] if *ten == '十' => Some(10),
        [one] => chinese_digit(*one),
        [ten, one] if *ten == '十' => Some(10 + chinese_digit(*one)?),
        [tens, '十'] => Some(chinese_digit(*tens)? * 10),
        [tens, '十', one] => Some(chinese_digit(*tens)? * 10 + chinese_digit(*one)?),
        _ => None,
    }
}

fn chinese_digit(character: char) -> Option<u32> {
    match character {
        '零' => Some(0),
        '一' => Some(1),
        '二' | '两' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    }
}

/// `后` / `以后` / `之后` starting at `index`.
fn later_suffix(chars: &[char], index: usize) -> bool {
    matches!(
        (chars.get(index).copied(), chars.get(index + 1).copied()),
        (Some('后'), _) | (Some('以' | '之'), Some('后'))
    )
}

/// `内` / `以内` / `之内` starting at `index`.
fn within_suffix(chars: &[char], index: usize) -> bool {
    matches!(
        (chars.get(index).copied(), chars.get(index + 1).copied()),
        (Some('内'), _) | (Some('以' | '之'), Some('内'))
    )
}

fn english_count(word: &str) -> Option<i64> {
    match word {
        "a" | "an" => Some(1),
        _ => word
            .parse::<i64>()
            .ok()
            .filter(|value| (1..=3650).contains(value)),
    }
}

fn add_days(date: NaiveDate, days: i64) -> Option<NaiveDate> {
    date.checked_add_signed(TimeDelta::try_days(days)?)
}

fn week_start(date: NaiveDate) -> Option<NaiveDate> {
    add_days(date, -i64::from(date.weekday().num_days_from_monday()))
}

fn last_day_of_month(year: i32, month: u32) -> Option<NaiveDate> {
    if !(1..=12).contains(&month) {
        return None;
    }
    let (next_year, next_month) = if month == 12 {
        (year.checked_add(1)?, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)?.pred_opt()
}

fn last_day_of(date: NaiveDate) -> Option<NaiveDate> {
    last_day_of_month(date.year(), date.month())
}

/// Adds calendar months, clamping the day to the target month's length.
fn add_months(date: NaiveDate, months: i32) -> Option<NaiveDate> {
    let index = i64::from(date.year()) * 12 + i64::from(date.month0()) + i64::from(months);
    let year = i32::try_from(index.div_euclid(12)).ok()?;
    let month = u32::try_from(index.rem_euclid(12)).ok()? + 1;
    let last = last_day_of_month(year, month)?;
    NaiveDate::from_ymd_opt(year, month, date.day().min(last.day()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFERENCE: &str = "2026-11-04T09:00:00+08:00"; // Wednesday in Shanghai.
    const SHANGHAI: &str = "Asia/Shanghai";

    fn resolve(phrase: &str, kind: TaskKind, timezone: &str, reference: &str) -> TaskTime {
        resolve_task_time(ResolveTimeInput {
            phrase: Some(phrase),
            kind,
            reference_date: reference,
            timezone,
        })
        .expect("resolves")
    }

    fn deadline(phrase: &str) -> TaskTime {
        resolve(phrase, TaskKind::Deadline, SHANGHAI, REFERENCE)
    }

    #[test]
    fn chinese_deadline_with_end_of_workday_hint() {
        let time = deadline("周五下班前");
        assert_eq!(time.due_at.as_deref(), Some("2026-11-06T10:00:00.000Z"));
        assert_eq!(time.timezone, SHANGHAI);
        assert_eq!(time.confidence, 0.65);
        assert_eq!(time.window_start, None);
        assert_eq!(time.window_end, None);
    }

    #[test]
    fn chinese_range_becomes_a_whole_day_window() {
        let time = resolve("下周一至周三", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(time.due_at, None);
        assert_eq!(
            time.window_start.as_deref(),
            Some("2026-11-08T16:00:00.000Z")
        );
        assert_eq!(time.window_end.as_deref(), Some("2026-11-11T15:59:59.999Z"));
        assert_eq!(time.confidence, 0.75);
    }

    #[test]
    fn a_phrase_clock_is_resolved_exactly() {
        let time = deadline("11月10日 18:00");
        assert_eq!(time.due_at.as_deref(), Some("2026-11-10T10:00:00.000Z"));
        assert_eq!(time.confidence, 0.9);
    }

    #[test]
    fn a_deadline_without_a_clock_lands_on_the_end_of_the_day() {
        let time = deadline("本周五前提交");
        assert_eq!(time.due_at.as_deref(), Some("2026-11-06T15:59:59.999Z"));
        assert_eq!(time.confidence, 0.7);
    }

    #[test]
    fn daylight_saving_days_use_the_real_offset() {
        let daylight = resolve(
            "3月8日 9:00",
            TaskKind::Deadline,
            "America/New_York",
            "2026-03-05T12:00:00Z",
        );
        assert_eq!(daylight.due_at.as_deref(), Some("2026-03-08T13:00:00.000Z"));

        let end_of_day = resolve(
            "3月8日",
            TaskKind::Deadline,
            "America/New_York",
            "2026-03-05T12:00:00Z",
        );
        assert_eq!(
            end_of_day.due_at.as_deref(),
            Some("2026-03-09T03:59:59.999Z")
        );
    }

    #[test]
    fn the_same_phrase_resolves_differently_per_zone() {
        let shanghai = resolve(
            "3月8日 9:00",
            TaskKind::Deadline,
            SHANGHAI,
            "2026-03-05T12:00:00Z",
        );
        assert_eq!(shanghai.due_at.as_deref(), Some("2026-03-08T01:00:00.000Z"));
    }

    #[test]
    fn a_nonexistent_local_time_is_the_first_valid_instant() {
        // 2026-03-08 02:30 does not exist in New York (02:00 -> 03:00 EDT).
        let time = resolve(
            "3月8日 2:30",
            TaskKind::Deadline,
            "America/New_York",
            "2026-03-05T12:00:00Z",
        );
        assert_eq!(time.due_at.as_deref(), Some("2026-03-08T07:00:00.000Z"));
    }

    #[test]
    fn an_ambiguous_local_time_takes_the_earlier_offset() {
        // 2026-11-01 01:30 occurs twice in New York; EDT (UTC-4) is earlier.
        let time = resolve(
            "11月1日 1:30",
            TaskKind::Deadline,
            "America/New_York",
            "2026-10-28T12:00:00Z",
        );
        assert_eq!(time.due_at.as_deref(), Some("2026-11-01T05:30:00.000Z"));
    }

    #[test]
    fn english_phrases_resolve_in_the_profile_zone() {
        let time = resolve(
            "Friday EOD",
            TaskKind::Deadline,
            "America/New_York",
            REFERENCE,
        );
        assert_eq!(time.due_at.as_deref(), Some("2026-11-06T23:00:00.000Z"));
        assert_eq!(time.confidence, 0.65);
    }

    #[test]
    fn relative_days_and_offsets_are_chinese_and_english() {
        assert_eq!(
            deadline("明天").due_at.as_deref(),
            Some("2026-11-05T15:59:59.999Z")
        );
        assert_eq!(
            deadline("后天").due_at.as_deref(),
            Some("2026-11-06T15:59:59.999Z")
        );
        assert_eq!(
            deadline("大后天").due_at.as_deref(),
            Some("2026-11-07T15:59:59.999Z")
        );
        assert_eq!(
            deadline("本周五").due_at.as_deref(),
            Some("2026-11-06T15:59:59.999Z")
        );
        assert_eq!(
            deadline("下周五").due_at.as_deref(),
            Some("2026-11-13T15:59:59.999Z")
        );
        assert_eq!(
            deadline("三天后").due_at.as_deref(),
            Some("2026-11-07T15:59:59.999Z")
        );
        assert_eq!(
            deadline("十天后").due_at.as_deref(),
            Some("2026-11-14T15:59:59.999Z")
        );
        assert_eq!(
            deadline("两周后").due_at.as_deref(),
            Some("2026-11-18T15:59:59.999Z")
        );
        assert_eq!(
            deadline("in 3 days").due_at.as_deref(),
            Some("2026-11-07T15:59:59.999Z")
        );
        assert_eq!(
            deadline("tomorrow").due_at.as_deref(),
            Some("2026-11-05T15:59:59.999Z")
        );
    }

    #[test]
    fn within_phrases_become_whole_day_windows() {
        let time = resolve("三天内", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(
            time.window_start.as_deref(),
            Some("2026-11-03T16:00:00.000Z")
        );
        assert_eq!(time.window_end.as_deref(), Some("2026-11-06T15:59:59.999Z"));

        let english = resolve("within 5 days", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(
            english.window_start.as_deref(),
            Some("2026-11-03T16:00:00.000Z")
        );
        assert_eq!(
            english.window_end.as_deref(),
            Some("2026-11-08T15:59:59.999Z")
        );
    }

    #[test]
    fn week_month_and_year_boundaries_resolve() {
        let week = resolve("下周", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(
            week.window_start.as_deref(),
            Some("2026-11-08T16:00:00.000Z")
        );
        assert_eq!(week.window_end.as_deref(), Some("2026-11-15T15:59:59.999Z"));

        let weekend = resolve("本周末", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(
            weekend.window_start.as_deref(),
            Some("2026-11-06T16:00:00.000Z")
        );
        assert_eq!(
            weekend.window_end.as_deref(),
            Some("2026-11-08T15:59:59.999Z")
        );

        let month = resolve("本月", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(
            month.window_start.as_deref(),
            Some("2026-10-31T16:00:00.000Z")
        );
        assert_eq!(
            month.window_end.as_deref(),
            Some("2026-11-30T15:59:59.999Z")
        );

        assert_eq!(
            deadline("月底").due_at.as_deref(),
            Some("2026-11-30T15:59:59.999Z")
        );
        assert_eq!(
            deadline("11月底").due_at.as_deref(),
            Some("2026-11-30T15:59:59.999Z")
        );
        assert_eq!(
            deadline("年底").due_at.as_deref(),
            Some("2026-12-31T15:59:59.999Z")
        );
    }

    #[test]
    fn weekday_ranges_mix_chinese_and_english() {
        let chinese = resolve("周五至周日", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(
            chinese.window_start.as_deref(),
            Some("2026-11-05T16:00:00.000Z")
        );
        assert_eq!(
            chinese.window_end.as_deref(),
            Some("2026-11-08T15:59:59.999Z")
        );

        let english = resolve(
            "Monday through Wednesday",
            TaskKind::Window,
            SHANGHAI,
            REFERENCE,
        );
        assert_eq!(
            english.window_start.as_deref(),
            Some("2026-11-08T16:00:00.000Z")
        );
        assert_eq!(
            english.window_end.as_deref(),
            Some("2026-11-11T15:59:59.999Z")
        );
    }

    #[test]
    fn explicit_clocks_survive_into_windows() {
        let time = resolve("下周一至周三 18:00", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(
            time.window_start.as_deref(),
            Some("2026-11-09T10:00:00.000Z")
        );
        assert_eq!(time.window_end.as_deref(), Some("2026-11-11T10:00:00.000Z"));
        assert_eq!(time.confidence, 0.85);
    }

    #[test]
    fn chinese_clock_forms_and_period_markers_resolve() {
        assert_eq!(
            deadline("明天下午3点").due_at.as_deref(),
            Some("2026-11-05T07:00:00.000Z")
        );
        assert_eq!(
            deadline("明天下午3点半").due_at.as_deref(),
            Some("2026-11-05T07:30:00.000Z")
        );
        assert_eq!(
            deadline("明天 5pm").due_at.as_deref(),
            Some("2026-11-05T09:00:00.000Z")
        );
        assert_eq!(
            deadline("明天9:30").due_at.as_deref(),
            Some("2026-11-05T01:30:00.000Z")
        );
        assert_eq!(
            deadline("明天上班前").due_at.as_deref(),
            Some("2026-11-05T01:00:00.000Z")
        );
    }

    #[test]
    fn month_day_without_a_year_is_the_next_occurrence() {
        // Deliberate deviation from chrono-node (which keeps the reference
        // year): 3月5日 is in the past, so the next occurrence is 2027.
        let time = deadline("3月5日");
        assert_eq!(time.due_at.as_deref(), Some("2027-03-05T15:59:59.999Z"));
    }

    #[test]
    fn a_bare_date_for_an_action_uses_local_noon() {
        let time = resolve("明天", TaskKind::Action, SHANGHAI, REFERENCE);
        assert_eq!(time.due_at.as_deref(), Some("2026-11-05T04:00:00.000Z"));
        assert_eq!(time.confidence, 0.7);
    }

    #[test]
    fn unresolvable_phrases_degrade_without_guessing() {
        let mut input = ResolveTimeInput {
            phrase: Some("尽快"),
            kind: TaskKind::Deadline,
            reference_date: REFERENCE,
            timezone: SHANGHAI,
        };
        let time = resolve_task_time(input).expect("degradation is not an error");
        assert_eq!(time.phrase.as_deref(), Some("尽快"));
        assert_eq!(time.due_at, None);
        assert_eq!(time.window_start, None);
        assert_eq!(time.window_end, None);
        assert_eq!(time.confidence, 0.0);
        assert_eq!(time.timezone, SHANGHAI);

        input.phrase = None;
        let blank = resolve_task_time(input).expect("blank");
        assert_eq!(blank.phrase, None);
        assert_eq!(blank.confidence, 0.0);
    }

    #[test]
    fn a_bad_reference_date_degrades_to_no_date() {
        let time = resolve("周五", TaskKind::Deadline, SHANGHAI, "not a date");
        assert_eq!(time.phrase.as_deref(), Some("周五"));
        assert_eq!(time.due_at, None);
        assert_eq!(time.confidence, 0.0);
    }

    #[test]
    fn evening_markers_and_spaced_prefixes_resolve_to_pm() {
        assert_eq!(
            deadline("今晚8点").due_at.as_deref(),
            Some("2026-11-04T12:00:00.000Z")
        );
        assert_eq!(
            deadline("明晚8点").due_at.as_deref(),
            Some("2026-11-05T12:00:00.000Z")
        );
        assert_eq!(
            deadline("周五晚8点").due_at.as_deref(),
            Some("2026-11-06T12:00:00.000Z")
        );
        assert_eq!(
            deadline("下午 3点").due_at.as_deref(),
            Some("2026-11-04T07:00:00.000Z")
        );
        assert_eq!(
            deadline("晚上 8 点").due_at.as_deref(),
            Some("2026-11-04T12:00:00.000Z")
        );
    }

    #[test]
    fn chinese_numeral_hours_and_minutes_resolve() {
        assert_eq!(
            deadline("下午三点").due_at.as_deref(),
            Some("2026-11-04T07:00:00.000Z")
        );
        assert_eq!(
            deadline("上午十点").due_at.as_deref(),
            Some("2026-11-04T02:00:00.000Z")
        );
        assert_eq!(
            deadline("晚上十一点").due_at.as_deref(),
            Some("2026-11-04T15:00:00.000Z")
        );
        assert_eq!(
            deadline("下午三点十分").due_at.as_deref(),
            Some("2026-11-04T07:10:00.000Z")
        );
    }

    #[test]
    fn clock_only_phrases_anchor_to_the_reference_day() {
        for (phrase, expected) in [
            ("下午3点", "2026-11-04T07:00:00.000Z"),
            ("3pm", "2026-11-04T07:00:00.000Z"),
            ("中午", "2026-11-04T04:00:00.000Z"),
        ] {
            let time = deadline(phrase);
            assert_eq!(time.due_at.as_deref(), Some(expected), "{phrase}");
            assert_eq!(time.confidence, 0.9, "{phrase}");
        }
    }

    #[test]
    fn month_prefixes_apply_to_bare_days() {
        assert_eq!(
            deadline("下月5号").due_at.as_deref(),
            Some("2026-12-05T15:59:59.999Z")
        );
        assert_eq!(
            deadline("下个月15日").due_at.as_deref(),
            Some("2026-12-15T15:59:59.999Z")
        );
        assert_eq!(
            deadline("上月5号").due_at.as_deref(),
            Some("2026-10-05T15:59:59.999Z")
        );
        assert_eq!(
            deadline("本月5号").due_at.as_deref(),
            Some("2026-11-05T15:59:59.999Z")
        );
    }

    #[test]
    fn ascii_hyphen_ranges_split_without_breaking_iso_dates() {
        let time = resolve("11月10日-11月12日", TaskKind::Window, SHANGHAI, REFERENCE);
        assert_eq!(
            time.window_start.as_deref(),
            Some("2026-11-09T16:00:00.000Z")
        );
        assert_eq!(time.window_end.as_deref(), Some("2026-11-12T15:59:59.999Z"));
        assert_eq!(time.due_at, None);

        let single = deadline("2026-11-10");
        assert_eq!(single.due_at.as_deref(), Some("2026-11-10T15:59:59.999Z"));
        assert_eq!(single.window_start, None);
        assert_eq!(single.window_end, None);
    }

    #[test]
    fn an_invalid_timezone_is_an_error() {
        let error = resolve_task_time(ResolveTimeInput {
            phrase: Some("周五"),
            kind: TaskKind::Deadline,
            reference_date: REFERENCE,
            timezone: "Mars/Olympus",
        })
        .expect_err("invalid zones are refused");
        assert!(matches!(error, TimeResolveError::InvalidTimezone { .. }));
    }
}
