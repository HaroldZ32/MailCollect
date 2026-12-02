//! Date and date-range semantics for the `date` rule field (requirements C3).
//!
//! A date leaf is `RuleField::Date` plus one of the operators in `DATE_OPS`,
//! an optional literal and an optional [`DateBasis`] (`sent` unless the rule
//! says `received`). This module owns the semantics of that leaf. It never reads
//! the clock itself: the caller passes a [`DateContext`] carrying `now` and the
//! profile timezone, so every result is reproducible and testable.
//!
//! ## Boundary rules (frozen: requirements C3 §二/§三)
//!
//! Day-granular comparisons happen on the **local calendar day** of the profile
//! timezone, with the half-open window `[D 00:00, D+1 00:00)`:
//!
//! | operator         | matches                              |
//! |------------------|--------------------------------------|
//! | `before D`       | `x <  D 00:00`                       |
//! | `after D`        | `x >= (D+1) 00:00`                   |
//! | `on D`           | `D 00:00 <= x < (D+1) 00:00`         |
//! | `on_or_after D`  | `x >= D 00:00`                       |
//! | `on_or_before D` | `x <  (D+1) 00:00`                   |
//!
//! `between A and B` keeps the frozen asymmetry: two **date literals** mean the
//! two whole days (`[A 00:00, B+1 00:00)`), while two **timestamps** mean the
//! closed instant interval `[A, B]`. A mixed pair generalises both — a date-only
//! endpoint is a whole local day, a timestamp endpoint keeps its exact instant.
//!
//! A timestamp literal inside a *day-granular* operator (`before`/`after`/`on`/
//! `on_or_*`) names the local day that instant falls on in the profile timezone,
//! so every operator keeps one definition: its operand is a day.
//!
//! Relative operators evaluate against `now` in the profile timezone: `today` is
//! today's local day; `last_n_days` is `[today-(N-1), tomorrow)` (N = 1..=3650,
//! today included); `this_week` is `[Monday, next Monday)`; `next_week` is the
//! seven days after that; `this_month` is `[1st 00:00, next month 1st 00:00)`.
//!
//! ## DST
//!
//! Boundaries come from the IANA database (via Jiff), never from a fixed UTC
//! offset:
//!
//! * an **ambiguous** local midnight (the clock falls back over it) resolves to
//!   the **earlier** of the two instants;
//! * a **non-existent** local midnight resolves to the first instant after the
//!   gap. If an entire date is skipped, its window is empty and the previous
//!   day ends at that same transition.
//!
//! `America/New_York` 2026-03-08 is therefore a 23-hour day and 2026-11-01 a
//! 25-hour day; tests pin both.
//!
//! ## Missing and invalid dates
//!
//! A message without a usable date is **false** for every date operator —
//! including `today` — so `NOT` over it is true; a missing date is never read as
//! the current day. `exists` / `notExists` report presence. The leaf shape is
//! validated first, so a malformed literal is a typed [`DateError`] even when the
//! message has no date.

use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use mc_shared::time::{first_valid, parse_day};

use crate::ast::{DateBasis, RULE_LAST_N_DAYS_MAX, RULE_LAST_N_DAYS_MIN, RuleOperator, RuleValue};

/// Why a date leaf could not be evaluated.
///
/// Every variant is a *rule* defect, never a message defect: a missing or
/// invalid message date is `false`, not an error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DateError {
    /// The literal is neither `YYYY-MM-DD` nor RFC 3339.
    #[error("invalid date literal `{literal}`: expected YYYY-MM-DD or RFC 3339")]
    Literal {
        /// The offending text.
        literal: String,
    },
    /// A date-valued operator was stored without a value.
    #[error("operator `{operator}` needs a date value")]
    MissingValue {
        /// The operator that lacks its value.
        operator: RuleOperator,
    },
    /// The value is not the shape the operator requires.
    #[error("operator `{operator}` received a {found} instead of the required value")]
    WrongValueType {
        /// The operator whose value is wrong.
        operator: RuleOperator,
        /// The JSON shape actually stored.
        found: &'static str,
    },
    /// A valueless operator was stored with a value.
    #[error("operator `{operator}` does not accept a value")]
    UnexpectedValue {
        /// The operator that takes no value.
        operator: RuleOperator,
    },
    /// `last_n_days` was stored outside the frozen `1..=3650` range.
    #[error("`last_n_days` needs an integer in {min}..={max}")]
    LastNDaysOutOfRange {
        /// Inclusive lower bound.
        min: u64,
        /// Inclusive upper bound.
        max: u64,
    },
    /// Calendar arithmetic ran past the representable date range.
    #[error("date out of the representable range: {value}")]
    OutOfRange {
        /// The value that overflowed.
        value: String,
    },
    /// The timezone skipped the entire local calendar date.
    #[error("no valid local time exists on {date} in {}", timezone.iana_name().unwrap_or("unknown timezone"))]
    NoLocalDay {
        /// The affected local date.
        date: Date,
        /// The timezone that skips it.
        timezone: TimeZone,
    },
    /// The operator is not a date operator at all (e.g. `contains`).
    #[error("operator `{operator}` is not a date operator")]
    UnsupportedOperator {
        /// The rejected operator.
        operator: RuleOperator,
    },
}

/// A parsed date literal: either a local calendar day or an exact instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateLiteral {
    /// `YYYY-MM-DD`: a whole local calendar day in the profile timezone.
    Day(Date),
    /// RFC 3339: an exact instant (any offset, normalised to UTC).
    Instant(Timestamp),
}

impl DateLiteral {
    /// Parses the frozen literal forms, exactly like the AST validator
    /// (`crate::parse`): `YYYY-MM-DD` or RFC 3339. No trimming, so a rule that
    /// the parser accepted always evaluates.
    ///
    /// # Errors
    ///
    /// Returns [`DateError::Literal`] when the text is neither form.
    pub fn parse(text: &str) -> Result<Self, DateError> {
        if let Ok(date) = parse_day(text) {
            return Ok(Self::Day(date));
        }
        if let Ok(instant) = mc_shared::time::parse_instant(text) {
            return Ok(Self::Instant(instant));
        }
        Err(DateError::Literal {
            literal: text.to_owned(),
        })
    }

    /// The local calendar day this literal denotes in `timezone`.
    ///
    /// A timestamp names the day it falls on locally, which is what makes the
    /// day-granular operators total over both literal forms.
    #[must_use]
    pub fn local_day(self, timezone: &TimeZone) -> Date {
        match self {
            Self::Day(date) => date,
            Self::Instant(instant) => timezone.to_datetime(instant).date(),
        }
    }
}

/// The half-open window `[start, end)` of one local calendar day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayWindow {
    /// First instant of the local day (inclusive).
    pub start: Timestamp,
    /// First instant of the next local day (exclusive).
    pub end: Timestamp,
}

impl DayWindow {
    /// Whether `at` falls inside `[start, end)`.
    #[must_use]
    pub fn contains(&self, at: Timestamp) -> bool {
        self.start <= at && at < self.end
    }
}

/// The clock and timezone a date leaf is evaluated against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateContext {
    now: Timestamp,
    timezone: TimeZone,
}

impl DateContext {
    /// Builds a context from an explicit instant and profile timezone. Tests and
    /// replays use this constructor so no result depends on the wall clock.
    #[must_use]
    pub fn new(now: Timestamp, timezone: TimeZone) -> Self {
        Self { now, timezone }
    }

    /// Builds a context locked to the current UTC instant.
    #[must_use]
    pub fn from_now(timezone: TimeZone) -> Self {
        Self::new(Timestamp::now(), timezone)
    }

    /// The instant relative operators are measured from.
    #[must_use]
    pub fn now(&self) -> Timestamp {
        self.now
    }

    /// The profile timezone.
    #[must_use]
    pub fn timezone(&self) -> &TimeZone {
        &self.timezone
    }

    /// Today's local calendar date in the profile timezone.
    #[must_use]
    pub fn today(&self) -> Date {
        self.timezone.to_datetime(self.now).date()
    }
}

/// Where [`resolve_timezone`] took the zone from; the UI marks the fallbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimezoneSource {
    /// The stored profile timezone (the normal case).
    Profile,
    /// The `TZ` environment variable.
    Environment,
    /// The operating system's zone database link.
    System,
    /// Nothing usable was found; UTC is the honest last resort.
    UtcFallback,
}

/// A resolved profile timezone plus its provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTimezone {
    /// The zone every boundary is cut in.
    pub timezone: TimeZone,
    /// Why this zone was chosen.
    pub source: TimezoneSource,
}

/// Resolves the timezone a rule is evaluated in: the profile's IANA zone when it
/// is valid, otherwise `TZ`, otherwise the system zone link, otherwise UTC
/// (requirements C3: "profile 无时区回退系统时区，UI 标明").
///
/// Cross-platform note: the system probe reads `/etc/localtime` (the usual
/// symlink into `zoneinfo`) and `/etc/timezone`; systems that keep the zone only
/// in a compiled file fall through to the UTC fallback, which the UI marks.
#[must_use]
pub fn resolve_timezone(profile: Option<&str>) -> ResolvedTimezone {
    if let Some(timezone) = profile.and_then(parse_iana) {
        return ResolvedTimezone {
            timezone,
            source: TimezoneSource::Profile,
        };
    }
    if let Some(timezone) = std::env::var("TZ").ok().as_deref().and_then(parse_iana) {
        return ResolvedTimezone {
            timezone,
            source: TimezoneSource::Environment,
        };
    }
    if let Some(timezone) = system_timezone() {
        return ResolvedTimezone {
            timezone,
            source: TimezoneSource::System,
        };
    }
    ResolvedTimezone {
        timezone: TimeZone::UTC,
        source: TimezoneSource::UtcFallback,
    }
}

fn parse_iana(name: &str) -> Option<TimeZone> {
    TimeZone::get(name.trim()).ok().filter(|zone| {
        zone.iana_name()
            .is_some_and(|canonical| canonical == name.trim())
            || name.trim() == "UTC"
    })
}

fn system_timezone() -> Option<TimeZone> {
    if let Ok(target) = std::fs::read_link("/etc/localtime")
        && let Some(name) = zoneinfo_name(&target)
    {
        return parse_iana(&name);
    }
    if let Ok(text) = std::fs::read_to_string("/etc/timezone") {
        return parse_iana(text.trim());
    }
    None
}

/// Extracts `Area/City` from a `/usr/share/zoneinfo/Area/City` path.
fn zoneinfo_name(path: &std::path::Path) -> Option<String> {
    let text = path.to_string_lossy();
    let (_, tail) = text.split_once("zoneinfo/")?;
    if tail.is_empty() {
        return None;
    }
    Some(tail.to_owned())
}

/// Parses one RFC 3339 instant, normalised to UTC; `None` when the text is not a
/// valid timestamp (the "invalid date" half of the missing-date rule).
#[must_use]
pub fn parse_instant(text: &str) -> Option<Timestamp> {
    mc_shared::time::parse_instant(text).ok()
}

/// Selects the instant a date leaf compares, applying the C3 fallback: `sent`
/// prefers the `Date` header and falls back to the receive time (ingest already
/// stores that fallback, so this is idempotent), while `received` uses the
/// receive time only.
#[must_use]
pub fn candidate_at(
    sent_at: Option<&str>,
    received_at: Option<&str>,
    basis: DateBasis,
) -> Option<Timestamp> {
    match basis {
        DateBasis::Sent => sent_at
            .and_then(parse_instant)
            .or_else(|| received_at.and_then(parse_instant)),
        DateBasis::Received => received_at.and_then(parse_instant),
    }
}

/// The first instant of the local day `date` in `timezone` (DST aware).
///
/// # Errors
///
/// Returns [`DateError::NoLocalDay`] if the zone skips the whole day and
/// [`DateError::OutOfRange`] at the edges of the representable calendar.
pub fn day_start(timezone: &TimeZone, date: Date) -> Result<Timestamp, DateError> {
    let start = day_boundary(timezone, date)?;
    if timezone.to_datetime(start).date() != date {
        return Err(DateError::NoLocalDay {
            date,
            timezone: timezone.clone(),
        });
    }
    Ok(start)
}

/// Resolves a civil-day boundary even when the date itself has no instants.
fn day_boundary(timezone: &TimeZone, date: Date) -> Result<Timestamp, DateError> {
    let out_of_range = || DateError::OutOfRange {
        value: date.to_string(),
    };
    first_valid(date.at(0, 0, 0, 0), timezone).ok_or_else(out_of_range)
}

fn next_day(date: Date) -> Result<Date, DateError> {
    date.tomorrow().map_err(|_| DateError::OutOfRange {
        value: date.to_string(),
    })
}

/// The whole local day `date` as `[start, end)`, empty on a skipped date.
///
/// # Errors
///
/// Returns [`DateError::OutOfRange`] if a boundary cannot be represented.
pub fn day_window(timezone: &TimeZone, date: Date) -> Result<DayWindow, DateError> {
    Ok(DayWindow {
        start: day_boundary(timezone, date)?,
        end: day_boundary(timezone, next_day(date)?)?,
    })
}

/// The local week containing `date`: from its Monday to the next Monday.
///
/// # Errors
///
/// Returns [`DateError::OutOfRange`] if a boundary cannot be represented.
pub fn week_window(timezone: &TimeZone, date: Date) -> Result<DayWindow, DateError> {
    let monday = date
        .checked_sub(i64::from(date.weekday().to_monday_zero_offset()).days())
        .map_err(|_| DateError::OutOfRange {
            value: date.to_string(),
        })?;
    let next_monday = monday
        .checked_add(7.days())
        .map_err(|_| DateError::OutOfRange {
            value: monday.to_string(),
        })?;
    Ok(DayWindow {
        start: day_boundary(timezone, monday)?,
        end: day_boundary(timezone, next_monday)?,
    })
}

/// The local calendar month containing `date`, as `[1st 00:00, next month 1st)`.
///
/// # Errors
///
/// Returns [`DateError::OutOfRange`] if a boundary cannot be represented.
pub fn month_window(timezone: &TimeZone, date: Date) -> Result<DayWindow, DateError> {
    let first = date.first_of_month();
    let next = first
        .checked_add(1.month())
        .map_err(|_| DateError::OutOfRange {
            value: date.to_string(),
        })?;
    Ok(DayWindow {
        start: day_boundary(timezone, first)?,
        end: day_boundary(timezone, next)?,
    })
}

fn value_kind(value: &RuleValue) -> &'static str {
    match value {
        RuleValue::String(_) => "string",
        RuleValue::Number(_) => "number",
        RuleValue::Bool(_) => "boolean",
        RuleValue::StringList(_) => "string list",
        RuleValue::DateRange(_) => "date range",
    }
}

fn date_literal_value(
    operator: RuleOperator,
    value: Option<&RuleValue>,
) -> Result<DateLiteral, DateError> {
    match value {
        Some(RuleValue::String(text)) => DateLiteral::parse(text),
        Some(other) => Err(DateError::WrongValueType {
            operator,
            found: value_kind(other),
        }),
        None => Err(DateError::MissingValue { operator }),
    }
}

fn last_n_days_value(value: Option<&RuleValue>) -> Result<u64, DateError> {
    let operator = RuleOperator::LastNDays;
    match value {
        Some(RuleValue::Number(number)) => number
            .as_u64()
            .filter(|count| (RULE_LAST_N_DAYS_MIN..=RULE_LAST_N_DAYS_MAX).contains(count))
            .ok_or(DateError::LastNDaysOutOfRange {
                min: RULE_LAST_N_DAYS_MIN,
                max: RULE_LAST_N_DAYS_MAX,
            }),
        Some(other) => Err(DateError::WrongValueType {
            operator,
            found: value_kind(other),
        }),
        None => Err(DateError::MissingValue { operator }),
    }
}

fn reject_value(operator: RuleOperator, value: Option<&RuleValue>) -> Result<(), DateError> {
    match value {
        None => Ok(()),
        Some(_) => Err(DateError::UnexpectedValue { operator }),
    }
}

fn between_window(
    timezone: &TimeZone,
    range: &crate::ast::DateRange,
) -> Result<(Timestamp, Timestamp, bool), DateError> {
    let from = DateLiteral::parse(&range.from)?;
    let to = DateLiteral::parse(&range.to)?;
    match (from, to) {
        (DateLiteral::Day(first), DateLiteral::Day(last)) => {
            // Two whole days: [A 00:00, B+1 00:00).
            Ok((
                day_boundary(timezone, first)?,
                day_boundary(timezone, next_day(last)?)?,
                false,
            ))
        }
        _ => {
            // At least one exact instant: each endpoint keeps its precision.
            let start = match from {
                DateLiteral::Day(date) => day_boundary(timezone, date)?,
                DateLiteral::Instant(instant) => instant,
            };
            let (end, inclusive) = match to {
                DateLiteral::Day(date) => (day_boundary(timezone, next_day(date)?)?, false),
                DateLiteral::Instant(instant) => (instant, true),
            };
            Ok((start, end, inclusive))
        }
    }
}

/// Evaluates one `date` leaf for one message.
///
/// `candidate` is the message's resolved instant for the leaf's [`DateBasis`]
/// (see [`candidate_at`]); `None` means missing **or invalid**, which is `false`
/// for every operator except `notExists`. The leaf shape is validated first, so
/// a malformed rule always reports its typed error, whatever the message holds.
///
/// # Errors
///
/// Returns a [`DateError`] for a rule defect: bad literal, wrong/missing value,
/// a value on a valueless operator, `last_n_days` outside `1..=3650`, or an
/// operator that is not a date operator.
pub fn evaluate(
    operator: RuleOperator,
    value: Option<&RuleValue>,
    candidate: Option<Timestamp>,
    context: &DateContext,
) -> Result<bool, DateError> {
    match operator {
        RuleOperator::Exists => {
            reject_value(operator, value)?;
            Ok(candidate.is_some())
        }
        RuleOperator::NotExists => {
            reject_value(operator, value)?;
            Ok(candidate.is_none())
        }
        RuleOperator::Before
        | RuleOperator::After
        | RuleOperator::On
        | RuleOperator::OnOrAfter
        | RuleOperator::OnOrBefore => {
            let literal = date_literal_value(operator, value)?;
            let day = literal.local_day(context.timezone());
            let DayWindow { start, end } = day_window(context.timezone(), day)?;
            let Some(at) = candidate else {
                return Ok(false);
            };
            let matched = match operator {
                RuleOperator::Before => at < start,
                RuleOperator::After => at >= end,
                RuleOperator::On => at >= start && at < end,
                RuleOperator::OnOrAfter => at >= start,
                RuleOperator::OnOrBefore => at < end,
                _ => return Err(DateError::UnsupportedOperator { operator }),
            };
            Ok(matched)
        }
        RuleOperator::Between => {
            let range = match value {
                Some(RuleValue::DateRange(range)) => range,
                Some(other) => {
                    return Err(DateError::WrongValueType {
                        operator,
                        found: value_kind(other),
                    });
                }
                None => return Err(DateError::MissingValue { operator }),
            };
            let (start, end, inclusive) = between_window(context.timezone(), range)?;
            let Some(at) = candidate else {
                return Ok(false);
            };
            Ok(at >= start && if inclusive { at <= end } else { at < end })
        }
        RuleOperator::Today
        | RuleOperator::ThisWeek
        | RuleOperator::NextWeek
        | RuleOperator::ThisMonth => {
            reject_value(operator, value)?;
            let Some(at) = candidate else {
                return Ok(false);
            };
            let today = context.today();
            let window = match operator {
                RuleOperator::Today => day_window(context.timezone(), today)?,
                RuleOperator::ThisWeek => week_window(context.timezone(), today)?,
                RuleOperator::NextWeek => {
                    let next_week =
                        today
                            .checked_add(7.days())
                            .map_err(|_| DateError::OutOfRange {
                                value: today.to_string(),
                            })?;
                    week_window(context.timezone(), next_week)?
                }
                RuleOperator::ThisMonth => month_window(context.timezone(), today)?,
                _ => return Err(DateError::UnsupportedOperator { operator }),
            };
            Ok(window.contains(at))
        }
        RuleOperator::LastNDays => {
            let days = i64::try_from(last_n_days_value(value)?).map_err(|_| {
                DateError::LastNDaysOutOfRange {
                    min: RULE_LAST_N_DAYS_MIN,
                    max: RULE_LAST_N_DAYS_MAX,
                }
            })?;
            let Some(at) = candidate else {
                return Ok(false);
            };
            let today = context.today();
            let first_day =
                today
                    .checked_sub((days - 1).days())
                    .map_err(|_| DateError::OutOfRange {
                        value: today.to_string(),
                    })?;
            let window = DayWindow {
                start: day_boundary(context.timezone(), first_day)?,
                end: day_boundary(context.timezone(), next_day(today)?)?,
            };
            Ok(window.contains(at))
        }
        _ => Err(DateError::UnsupportedOperator { operator }),
    }
}

/// [`evaluate`] for a stored timestamp text: an unparseable one counts as a
/// missing date (`false`), never as "today".
///
/// # Errors
///
/// Propagates [`DateError`] from [`evaluate`].
pub fn evaluate_text(
    operator: RuleOperator,
    value: Option<&RuleValue>,
    candidate: Option<&str>,
    context: &DateContext,
) -> Result<bool, DateError> {
    evaluate(operator, value, candidate.and_then(parse_instant), context)
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, civil::Time};

    use super::*;
    use crate::ast::DateRange;

    fn tz(name: &str) -> TimeZone {
        TimeZone::get(name).expect("IANA timezone")
    }

    fn utc(text: &str) -> Timestamp {
        text.parse().expect("RFC 3339 instant")
    }

    fn shanghai() -> TimeZone {
        tz("Asia/Shanghai")
    }

    fn new_york() -> TimeZone {
        tz("America/New_York")
    }

    /// A context at 2026-11-12 10:00 in Shanghai (02:00 UTC).
    fn shanghai_context() -> DateContext {
        DateContext::new(utc("2026-11-12T02:00:00Z"), shanghai())
    }

    fn string_value(text: &str) -> Option<RuleValue> {
        Some(RuleValue::String(text.to_owned()))
    }

    fn range_value(from: &str, to: &str) -> Option<RuleValue> {
        Some(RuleValue::DateRange(DateRange {
            from: from.to_owned(),
            to: to.to_owned(),
        }))
    }

    fn number_value(count: u64) -> Option<RuleValue> {
        Some(RuleValue::Number(serde_json::Number::from(count)))
    }

    /// Evaluates `operator literal` against one instant in Shanghai.
    fn matches(operator: RuleOperator, value: Option<RuleValue>, at: &str) -> bool {
        evaluate(operator, value.as_ref(), Some(utc(at)), &shanghai_context()).expect("evaluate")
    }

    #[test]
    fn literals_parse_both_frozen_forms_and_reject_everything_else() {
        let day = Date::new(2026, 11, 12).expect("date");
        assert_eq!(DateLiteral::parse("2026-11-12"), Ok(DateLiteral::Day(day)));
        assert_eq!(
            DateLiteral::parse("2026-11-12T10:00:00+08:00"),
            Ok(DateLiteral::Instant(utc("2026-11-12T02:00:00Z")))
        );
        assert_eq!(
            DateLiteral::parse("2026-11-12T02:00:00Z"),
            Ok(DateLiteral::Instant(utc("2026-11-12T02:00:00Z")))
        );
        for broken in [
            "2026-11-12T10:00:00", // RFC 3339 without an offset
            "2026-13-01",
            "12/11/2026",
            "2026-11-12 ",
            "",
        ] {
            assert!(
                matches!(DateLiteral::parse(broken), Err(DateError::Literal { .. })),
                "`{broken}` must be rejected"
            );
        }
    }

    #[test]
    fn a_timestamp_literal_names_its_local_day() {
        let literal = DateLiteral::parse("2026-11-11T20:00:00Z").expect("instant");
        assert_eq!(
            literal.local_day(&shanghai()),
            Date::new(2026, 11, 12).expect("date"),
            "20:00 UTC is already the 12th in Shanghai"
        );
        assert_eq!(
            literal.local_day(&new_york()),
            Date::new(2026, 11, 11).expect("date"),
            "the same instant is still the 11th in New York"
        );
    }

    #[test]
    fn a_plain_day_window_is_half_open() {
        let date = Date::new(2026, 11, 12).expect("date");
        let window = day_window(&shanghai(), date).expect("window");
        assert_eq!(window.start, utc("2026-11-11T16:00:00Z"));
        assert_eq!(window.end, utc("2026-11-12T16:00:00Z"));
        assert!(window.contains(window.start));
        assert!(!window.contains(window.end));
        assert!(window.contains(utc("2026-11-12T15:59:59.999Z")));
    }

    #[test]
    fn new_york_spring_forward_day_is_twenty_three_hours() {
        let date = Date::new(2026, 3, 8).expect("date");
        let window = day_window(&new_york(), date).expect("window");
        assert_eq!(window.start, utc("2026-03-08T05:00:00Z"));
        assert_eq!(window.end, utc("2026-03-09T04:00:00Z"));
        assert_eq!(window.end - window.start, SignedDuration::from_hours(23));

        let context = DateContext::new(utc("2026-03-08T12:00:00Z"), new_york());
        let on = |at: &str| {
            evaluate(
                RuleOperator::On,
                string_value("2026-03-08").as_ref(),
                Some(utc(at)),
                &context,
            )
            .expect("evaluate")
        };
        assert!(!on("2026-03-08T04:59:59Z"), "one second before the day");
        assert!(on("2026-03-08T05:00:00Z"), "midnight EST");
        assert!(on("2026-03-09T03:59:59.999Z"), "the last millisecond");
        assert!(!on("2026-03-09T04:00:00Z"), "midnight EDT of the next day");
    }

    #[test]
    fn new_york_fall_back_day_is_twenty_five_hours() {
        let date = Date::new(2026, 11, 1).expect("date");
        let window = day_window(&new_york(), date).expect("window");
        assert_eq!(window.start, utc("2026-11-01T04:00:00Z"));
        assert_eq!(window.end, utc("2026-11-02T05:00:00Z"));
        assert_eq!(window.end - window.start, SignedDuration::from_hours(25));

        let context = DateContext::new(utc("2026-11-01T12:00:00Z"), new_york());
        let on = |at: &str| {
            evaluate(
                RuleOperator::On,
                string_value("2026-11-01").as_ref(),
                Some(utc(at)),
                &context,
            )
            .expect("evaluate")
        };
        assert!(!on("2026-11-01T03:59:59Z"));
        assert!(on("2026-11-01T04:00:00Z"), "midnight EDT");
        assert!(on("2026-11-02T04:59:59Z"), "the extra hour");
        assert!(!on("2026-11-02T05:00:00Z"));
    }

    #[test]
    fn an_ambiguous_midnight_takes_the_earlier_instant() {
        // Havana falls back over midnight on 2026-11-01: 00:00 occurs twice.
        let havana = tz("America/Havana");
        let date = Date::new(2026, 11, 1).expect("date");
        let start = day_start(&havana, date).expect("day start");
        assert_eq!(
            start,
            utc("2026-11-01T04:00:00Z"),
            "the earlier (CDT) occurrence wins"
        );
        assert_ne!(start, utc("2026-11-01T05:00:00Z"));
    }

    #[test]
    fn a_missing_local_midnight_starts_at_the_first_valid_minute() {
        // Santiago jumps from 00:00 to 01:00 on 2026-09-06.
        let santiago = tz("America/Santiago");
        let date = Date::new(2026, 9, 6).expect("date");
        let start = day_start(&santiago, date).expect("day start");
        assert_eq!(start, utc("2026-09-06T04:00:00Z"));
        let local = santiago.to_datetime(start);
        assert_eq!(local.date(), date);
        assert_eq!(
            local.time(),
            Time::new(1, 0, 0, 0).expect("time"),
            "the day starts at 01:00 because 00:00 does not exist"
        );
    }

    #[test]
    fn historical_monrovia_midnight_gap_ends_at_the_exact_second() {
        let zone = tz("Africa/Monrovia");
        let day = Date::new(1972, 1, 7).expect("date");
        let first = utc("1972-01-07T00:44:30Z");
        assert_eq!(day_start(&zone, day), Ok(first));
        let window = day_window(&zone, day).expect("window");
        assert!(window.contains(first));
        assert!(!window.contains(utc("1972-01-07T00:44:29.999Z")));
    }

    #[test]
    fn historical_apia_skipped_date_is_an_empty_window_and_ends_the_previous_day() {
        let zone = tz("Pacific/Apia");
        let prior_day = Date::new(2011, 12, 29).expect("date");
        let skipped = prior_day.tomorrow().expect("next date");
        let transition = utc("2011-12-30T10:00:00Z");
        let before = utc("2011-12-30T09:59:59.999Z");
        let window = day_window(&zone, prior_day).expect("previous day window");
        assert_eq!(window.start, utc("2011-12-29T10:00:00Z"));
        assert_eq!(window.end, transition);
        let empty = day_window(&zone, skipped).expect("skipped day window");
        assert_eq!(empty.start, transition);
        assert_eq!(empty.end, transition);
        assert_eq!(
            day_start(&zone, skipped),
            Err(DateError::NoLocalDay {
                date: skipped,
                timezone: zone.clone()
            })
        );

        let context = DateContext::new(before, zone);
        for (operator, value) in [
            (RuleOperator::On, string_value("2011-12-29")),
            (
                RuleOperator::Between,
                range_value("2011-12-29", "2011-12-30"),
            ),
            (RuleOperator::Today, None),
            (RuleOperator::LastNDays, number_value(1)),
        ] {
            assert_eq!(
                evaluate(operator, value.as_ref(), Some(before), &context),
                Ok(true)
            );
            assert_eq!(
                evaluate(operator, value.as_ref(), Some(transition), &context),
                Ok(false)
            );
        }
        for (operator, expected_before) in [
            (RuleOperator::On, false),
            (RuleOperator::Before, true),
            (RuleOperator::After, false),
        ] {
            let value = string_value("2011-12-30");
            assert_eq!(
                evaluate(operator, value.as_ref(), Some(before), &context),
                Ok(expected_before)
            );
            assert_eq!(
                evaluate(operator, value.as_ref(), Some(transition), &context),
                Ok(operator == RuleOperator::After)
            );
        }
    }

    #[test]
    fn before_and_after_are_day_granular() {
        assert!(matches(
            RuleOperator::Before,
            string_value("2026-11-12"),
            "2026-11-11T15:59:59Z"
        ));
        assert!(!matches(
            RuleOperator::Before,
            string_value("2026-11-12"),
            "2026-11-11T16:00:00Z"
        ));
        assert!(!matches(
            RuleOperator::After,
            string_value("2026-11-12"),
            "2026-11-12T15:59:59Z"
        ));
        assert!(matches(
            RuleOperator::After,
            string_value("2026-11-12"),
            "2026-11-12T16:00:00Z"
        ));
    }

    #[test]
    fn on_covers_the_whole_local_day() {
        assert!(!matches(
            RuleOperator::On,
            string_value("2026-11-12"),
            "2026-11-11T15:59:59.999Z"
        ));
        assert!(matches(
            RuleOperator::On,
            string_value("2026-11-12"),
            "2026-11-11T16:00:00Z"
        ));
        assert!(matches(
            RuleOperator::On,
            string_value("2026-11-12"),
            "2026-11-12T15:59:59.999Z"
        ));
        assert!(!matches(
            RuleOperator::On,
            string_value("2026-11-12"),
            "2026-11-12T16:00:00Z"
        ));
    }

    #[test]
    fn on_or_after_and_on_or_before_are_half_open_at_the_far_end() {
        let probes = [
            "2026-11-11T15:59:59Z", // 2026-11-11 23:59:59 local
            "2026-11-11T16:00:00Z", // 2026-11-12 00:00 local
            "2026-11-12T15:59:59Z", // 2026-11-12 23:59:59 local
            "2026-11-12T16:00:00Z", // 2026-11-13 00:00 local
        ];
        let on_or_after: Vec<bool> = probes
            .iter()
            .map(|at| matches(RuleOperator::OnOrAfter, string_value("2026-11-12"), at))
            .collect();
        assert_eq!(
            on_or_after,
            vec![false, true, true, true],
            "on_or_after starts at D 00:00 and keeps matching later days"
        );
        let on_or_before: Vec<bool> = probes
            .iter()
            .map(|at| matches(RuleOperator::OnOrBefore, string_value("2026-11-12"), at))
            .collect();
        assert_eq!(
            on_or_before,
            vec![true, true, true, false],
            "on_or_before ends before (D+1) 00:00, so earlier days match too"
        );
    }

    #[test]
    fn between_two_dates_covers_both_whole_days() {
        let value = range_value("2026-11-12", "2026-11-14");
        assert!(!matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-11T15:59:59Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-11T16:00:00Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-14T15:59:59Z"
        ));
        assert!(!matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-14T16:00:00Z"
        ));
    }

    #[test]
    fn between_one_whole_day_is_the_on_window() {
        let value = range_value("2026-11-12", "2026-11-12");
        assert!(!matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-11T15:59:59Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-11T16:00:00Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-12T15:59:59.999Z"
        ));
        assert!(!matches(
            RuleOperator::Between,
            value,
            "2026-11-12T16:00:00Z"
        ));
    }

    #[test]
    fn between_two_timestamps_is_a_closed_interval() {
        let value = range_value("2026-11-12T10:00:00Z", "2026-11-12T12:00:00Z");
        assert!(!matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-12T09:59:59.999Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-12T10:00:00Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-12T12:00:00Z"
        ));
        assert!(!matches(
            RuleOperator::Between,
            value,
            "2026-11-12T12:00:00.001Z"
        ));
    }

    #[test]
    fn between_mixed_endpoints_keep_each_precision() {
        let value = range_value("2026-11-12T10:00:00Z", "2026-11-12");
        assert!(!matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-12T09:59:59Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-12T10:00:00Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-12T15:59:59Z"
        ));
        assert!(!matches(
            RuleOperator::Between,
            value,
            "2026-11-12T16:00:00Z"
        ));

        let value = range_value("2026-11-12", "2026-11-12T02:00:00Z");
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-11T16:00:00Z"
        ));
        assert!(matches(
            RuleOperator::Between,
            value.clone(),
            "2026-11-12T02:00:00Z"
        ));
        assert!(!matches(
            RuleOperator::Between,
            value,
            "2026-11-12T02:00:00.001Z"
        ));
    }

    #[test]
    fn between_reversed_dates_match_nothing() {
        let value = range_value("2026-11-14", "2026-11-12");
        for at in [
            "2026-11-11T16:00:00Z",
            "2026-11-12T00:00:00Z",
            "2026-11-14T00:00:00Z",
        ] {
            assert!(!matches(RuleOperator::Between, value.clone(), at), "{at}");
        }
    }

    #[test]
    fn today_follows_the_profile_timezone() {
        let now = utc("2026-11-12T02:00:00Z");
        let shanghai_context = DateContext::new(now, tz("Asia/Shanghai"));
        let new_york_context = DateContext::new(now, tz("America/New_York"));
        assert_eq!(
            shanghai_context.today(),
            Date::new(2026, 11, 12).expect("date")
        );
        assert_eq!(
            new_york_context.today(),
            Date::new(2026, 11, 11).expect("date")
        );

        // 2026-11-11 18:00 in Shanghai but 05:00 in New York: only New York's
        // "today" covers it.
        let at = Some(utc("2026-11-11T10:00:00Z"));
        let in_shanghai =
            evaluate(RuleOperator::Today, None, at, &shanghai_context).expect("evaluate");
        let in_new_york =
            evaluate(RuleOperator::Today, None, at, &new_york_context).expect("evaluate");
        assert!(!in_shanghai);
        assert!(in_new_york);
    }

    #[test]
    fn last_n_days_includes_today_and_crosses_spring_forward_by_calendar() {
        let context = DateContext::new(utc("2026-03-09T12:00:00Z"), new_york());
        let value = number_value(2);
        let check = |at: &str| {
            evaluate(
                RuleOperator::LastNDays,
                value.as_ref(),
                Some(utc(at)),
                &context,
            )
            .expect("evaluate")
        };
        assert!(!check("2026-03-08T04:59:59Z"), "before the first day");
        assert!(check("2026-03-08T05:00:00Z"), "start of 2026-03-08 EST");
        assert!(check("2026-03-10T03:59:59Z"), "end of today");
        assert!(!check("2026-03-10T04:00:00Z"), "tomorrow");
    }

    #[test]
    fn last_n_days_of_one_is_today_only() {
        let value = number_value(1);
        assert!(!matches(
            RuleOperator::LastNDays,
            value.clone(),
            "2026-11-11T15:59:59Z"
        ));
        assert!(matches(
            RuleOperator::LastNDays,
            value.clone(),
            "2026-11-11T16:00:00Z"
        ));
        assert!(matches(
            RuleOperator::LastNDays,
            value,
            "2026-11-12T15:59:59.999Z"
        ));
        assert!(!matches(
            RuleOperator::LastNDays,
            number_value(1),
            "2026-11-12T16:00:00Z"
        ));
    }

    #[test]
    fn last_n_days_outside_the_frozen_range_is_rejected() {
        let context = shanghai_context();
        for count in [0, 3651] {
            let value = number_value(count);
            let outcome = evaluate(
                RuleOperator::LastNDays,
                value.as_ref(),
                Some(utc("2026-11-12T00:00:00Z")),
                &context,
            );
            assert!(
                matches!(outcome, Err(DateError::LastNDaysOutOfRange { .. })),
                "{count} must be rejected"
            );
        }
        let wrong = string_value("7");
        let outcome = evaluate(
            RuleOperator::LastNDays,
            wrong.as_ref(),
            Some(utc("2026-11-12T00:00:00Z")),
            &context,
        );
        assert!(matches!(outcome, Err(DateError::WrongValueType { .. })));
        let missing = evaluate(RuleOperator::LastNDays, None, None, &context);
        assert!(matches!(missing, Err(DateError::MissingValue { .. })));
    }

    #[test]
    fn this_week_and_next_week_start_on_monday() {
        // 2026-11-12 is a Thursday; the week starts on 2026-11-09.
        let context = shanghai_context();
        let this_week = evaluate(
            RuleOperator::ThisWeek,
            None,
            Some(utc("2026-11-08T16:00:00Z")),
            &context,
        )
        .expect("evaluate");
        assert!(this_week, "Monday 00:00 local belongs to this week");

        let week = week_window(&shanghai(), context.today()).expect("window");
        assert_eq!(week.start, utc("2026-11-08T16:00:00Z"));
        assert_eq!(week.end, utc("2026-11-15T16:00:00Z"));

        assert!(!matches(
            RuleOperator::ThisWeek,
            None,
            "2026-11-08T15:59:59Z"
        ));
        assert!(!matches(
            RuleOperator::ThisWeek,
            None,
            "2026-11-15T16:00:00Z"
        ));
        assert!(matches(
            RuleOperator::NextWeek,
            None,
            "2026-11-15T16:00:00Z"
        ));
        assert!(!matches(
            RuleOperator::NextWeek,
            None,
            "2026-11-22T16:00:00Z"
        ));
        assert!(!matches(
            RuleOperator::NextWeek,
            None,
            "2026-11-08T16:00:00Z"
        ));
    }

    #[test]
    fn a_sunday_belongs_to_the_week_that_started_six_days_earlier() {
        let sunday = Date::new(2026, 11, 15).expect("date");
        let week = week_window(&shanghai(), sunday).expect("window");
        assert_eq!(week.start, utc("2026-11-08T16:00:00Z"));
    }

    #[test]
    fn this_month_covers_the_local_calendar_month() {
        let context = shanghai_context();
        assert!(!matches(
            RuleOperator::ThisMonth,
            None,
            "2026-10-31T15:59:59Z"
        ));
        assert!(matches(
            RuleOperator::ThisMonth,
            None,
            "2026-10-31T16:00:00Z"
        ));
        assert!(matches(
            RuleOperator::ThisMonth,
            None,
            "2026-11-30T15:59:59.999Z"
        ));
        assert!(!matches(
            RuleOperator::ThisMonth,
            None,
            "2026-11-30T16:00:00Z"
        ));
        let month = month_window(&shanghai(), context.today()).expect("window");
        assert_eq!(month.start, utc("2026-10-31T16:00:00Z"));
        assert_eq!(month.end, utc("2026-11-30T16:00:00Z"));
    }

    #[test]
    fn a_missing_date_is_false_for_every_operator_and_never_today() {
        let context = DateContext::new(utc("2026-11-12T02:00:00Z"), shanghai());
        let cases: Vec<(RuleOperator, Option<RuleValue>)> = vec![
            (RuleOperator::Before, string_value("2026-11-12")),
            (RuleOperator::After, string_value("2026-11-12")),
            (RuleOperator::On, string_value("2026-11-12")),
            (RuleOperator::OnOrAfter, string_value("2026-11-12")),
            (RuleOperator::OnOrBefore, string_value("2026-11-12")),
            (
                RuleOperator::Between,
                range_value("2026-11-12", "2026-11-12"),
            ),
            (RuleOperator::Today, None),
            (RuleOperator::LastNDays, number_value(3)),
            (RuleOperator::ThisWeek, None),
            (RuleOperator::NextWeek, None),
            (RuleOperator::ThisMonth, None),
        ];
        for (operator, value) in cases {
            let matched = evaluate(operator, value.as_ref(), None, &context).expect("evaluate");
            assert!(
                !matched,
                "{operator} must be false for a missing date, not today"
            );
        }
        assert!(!evaluate(RuleOperator::Exists, None, None, &context).expect("exists"));
        assert!(evaluate(RuleOperator::NotExists, None, None, &context).expect("not exists"));
    }

    #[test]
    fn exists_and_not_exists_report_presence_only() {
        let context = shanghai_context();
        let at = Some(utc("2026-11-11T16:00:00Z"));
        assert!(evaluate(RuleOperator::Exists, None, at, &context).expect("exists"));
        assert!(!evaluate(RuleOperator::NotExists, None, at, &context).expect("not exists"));
        for operator in [RuleOperator::Exists, RuleOperator::NotExists] {
            let outcome = evaluate(operator, string_value("2026-11-12").as_ref(), at, &context);
            assert!(matches!(outcome, Err(DateError::UnexpectedValue { .. })));
        }
    }

    #[test]
    fn invalid_candidate_text_counts_as_missing() {
        let context = shanghai_context();
        let invalid = Some("not a timestamp");
        assert!(
            !evaluate_text(
                RuleOperator::On,
                string_value("2026-11-12").as_ref(),
                invalid,
                &context
            )
            .expect("evaluate")
        );
        assert!(!evaluate_text(RuleOperator::Exists, None, invalid, &context).expect("exists"));
        assert!(
            evaluate_text(RuleOperator::NotExists, None, invalid, &context).expect("not exists")
        );
        // The same text path still matches a valid timestamp.
        assert!(
            evaluate_text(
                RuleOperator::On,
                string_value("2026-11-12").as_ref(),
                Some("2026-11-12T01:00:00Z"),
                &context
            )
            .expect("evaluate")
        );
    }

    #[test]
    fn rule_defects_are_typed_errors_even_without_a_date() {
        let context = shanghai_context();
        let cases = [
            (
                RuleOperator::On,
                string_value("2026-13-01"),
                DateError::Literal {
                    literal: "2026-13-01".to_owned(),
                },
            ),
            (
                RuleOperator::Before,
                number_value(1),
                DateError::WrongValueType {
                    operator: RuleOperator::Before,
                    found: "number",
                },
            ),
            (
                RuleOperator::Before,
                None,
                DateError::MissingValue {
                    operator: RuleOperator::Before,
                },
            ),
            (
                RuleOperator::Between,
                string_value("2026-11-12"),
                DateError::WrongValueType {
                    operator: RuleOperator::Between,
                    found: "string",
                },
            ),
            (
                RuleOperator::Between,
                range_value("2026-11-12", "oops"),
                DateError::Literal {
                    literal: "oops".to_owned(),
                },
            ),
            (
                RuleOperator::Today,
                string_value("2026-11-12"),
                DateError::UnexpectedValue {
                    operator: RuleOperator::Today,
                },
            ),
            (
                RuleOperator::Contains,
                string_value("x"),
                DateError::UnsupportedOperator {
                    operator: RuleOperator::Contains,
                },
            ),
        ];
        for (operator, value, expected) in cases {
            let outcome = evaluate(operator, value.as_ref(), None, &context);
            assert_eq!(outcome, Err(expected), "{operator}");
        }
    }

    #[test]
    fn candidate_selection_follows_the_sent_then_received_fallback() {
        let sent = Some("2026-11-12T02:00:00Z");
        let received = Some("2026-11-12T03:00:00Z");
        assert_eq!(
            candidate_at(sent, received, DateBasis::Sent),
            Some(utc("2026-11-12T02:00:00Z"))
        );
        assert_eq!(
            candidate_at(Some("broken"), received, DateBasis::Sent),
            Some(utc("2026-11-12T03:00:00Z")),
            "an invalid Date header falls back to the receive time"
        );
        assert_eq!(
            candidate_at(Some("broken"), Some("also broken"), DateBasis::Sent),
            None
        );
        assert_eq!(
            candidate_at(sent, received, DateBasis::Received),
            Some(utc("2026-11-12T03:00:00Z")),
            "the received basis never borrows the Date header"
        );
        assert_eq!(candidate_at(sent, None, DateBasis::Received), None);
    }

    #[test]
    fn the_profile_timezone_wins_and_fallbacks_are_marked() {
        let resolved = resolve_timezone(Some("Asia/Shanghai"));
        assert_eq!(resolved.timezone, shanghai());
        assert_eq!(resolved.source, TimezoneSource::Profile);

        let resolved = resolve_timezone(Some("UTC"));
        assert_eq!(resolved.timezone, TimeZone::UTC);
        assert_eq!(resolved.source, TimezoneSource::Profile);

        for invalid in [Some("Mars/Olympus"), None] {
            let resolved = resolve_timezone(invalid);
            assert_ne!(
                resolved.source,
                TimezoneSource::Profile,
                "an unusable profile must be reported as a fallback"
            );
        }
    }

    #[test]
    fn a_context_builds_its_today_from_its_own_instant() {
        let context = DateContext::from_now(tz("UTC"));
        assert_eq!(context.today(), tz("UTC").to_datetime(context.now()).date());
    }
}
