//! Instant and local time rules shared by persistence, mail and task dates.

use jiff::{
    Timestamp,
    civil::{Date, DateTime},
    tz::{AmbiguousOffset, TimeZone},
};

#[derive(Debug, thiserror::Error)]
pub enum ParseTimeError {
    #[error("expected an RFC 3339 timestamp")]
    Shape,
    #[error(transparent)]
    Value(#[from] jiff::Error),
}

/// Parses the application's existing RFC 3339 strings, including UTC offsets.
///
/// The wire format requires a complete clock and a numeric offset or `Z`.
/// Jiff also accepts date-only times, offset seconds and zone annotations;
/// those forms belong to other formats and are kept out of this boundary.
pub fn parse_instant(text: &str) -> Result<Timestamp, ParseTimeError> {
    let bytes = text.as_bytes();
    let Some(clock) = bytes.get(..19) else {
        return Err(ParseTimeError::Shape);
    };
    for (index, &byte) in clock.iter().enumerate() {
        let valid = match index {
            4 | 7 => byte == b'-',
            10 => matches!(byte, b'T' | b't' | b' '),
            13 | 16 => byte == b':',
            _ => byte.is_ascii_digit(),
        };
        if !valid {
            return Err(ParseTimeError::Shape);
        }
    }
    let tail = &bytes[19..];
    let (fraction, offset) = match tail.strip_prefix(b".") {
        Some(tail) => {
            let digits = tail.iter().take_while(|c| c.is_ascii_digit()).count();
            if digits == 0 {
                return Err(ParseTimeError::Shape);
            }
            (&tail[..digits], &tail[digits..])
        }
        None => (&b""[..], tail),
    };
    match offset {
        [b'Z' | b'z'] => {}
        [b'+' | b'-', h1, h2, b':', m1, m2]
            if [h1, h2, m1, m2].into_iter().all(u8::is_ascii_digit) => {}
        _ => return Err(ParseTimeError::Shape),
    }
    if fraction.len() > 9 {
        let offset_start = text.len() - offset.len();
        return Ok(format!("{}{}", &text[..29], &text[offset_start..]).parse()?);
    }
    Ok(text.parse()?)
}

/// Resolves a fold to the earlier instant and a gap to the transition itself.
/// This applies the same rule at midnight and at explicit local clock times.
pub fn first_valid(when: DateTime, zone: &TimeZone) -> Option<Timestamp> {
    let ambiguous = zone.to_ambiguous_timestamp(when);
    let gap = matches!(ambiguous.offset(), AmbiguousOffset::Gap { .. });
    let earlier = ambiguous.earlier().ok()?;
    if gap {
        zone.following(earlier)
            .next()
            .map(|transition| transition.timestamp())
    } else {
        Some(earlier)
    }
}

/// The legacy date-only grammar used for query strings and rule operands.
pub fn parse_day(text: &str) -> Result<Date, jiff::Error> {
    Date::strptime("%Y-%m-%d", text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_storage_spelling_and_offset_instants_are_stable() {
        let source = parse_instant("2026-11-07T10:02:03.012345678+05:30").expect("offset");
        assert_eq!(
            source,
            parse_instant("2026-11-07T04:32:03.012345678Z").expect("UTC")
        );
        assert_eq!(format!("{source:.3}"), "2026-11-07T04:32:03.012Z");
        assert_eq!(format!("{source:.0}"), "2026-11-07T04:32:03Z");
        assert_eq!(
            source,
            parse_instant("2026-11-07t04:32:03.012345678999z").expect("fraction")
        );
        for invalid in [
            "2026-11-07",
            "2026-11-07T04:32Z",
            "2026-11-07T04:32:03Z[UTC]",
            "2026-11-07T04:32:03+00:00:01",
        ] {
            assert!(parse_instant(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn resolves_real_transitions_instead_of_offsetting_the_requested_wall_time() {
        for (zone, wall, expected) in [
            (
                "America/New_York",
                "2026-03-08T02:30:00",
                "2026-03-08T07:00:00Z",
            ),
            (
                "America/New_York",
                "2026-11-01T01:30:00",
                "2026-11-01T05:30:00Z",
            ),
            (
                "Africa/Monrovia",
                "1972-01-07T00:00:00",
                "1972-01-07T00:44:30Z",
            ),
            (
                "Pacific/Apia",
                "2011-12-30T00:00:00",
                "2011-12-30T10:00:00Z",
            ),
        ] {
            let zone = TimeZone::get(zone).expect("zone");
            assert_eq!(
                first_valid(wall.parse().expect("civil"), &zone),
                Some(parse_instant(expected).expect("instant"))
            );
        }
    }
}
