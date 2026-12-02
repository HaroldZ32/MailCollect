//! RFC 3501 INTERNALDATE at the wire/date boundary.

use jiff::fmt::strtime::{self, BrokenDownTime};

fn fields(raw: &str) -> Option<BrokenDownTime> {
    // The RFC permits a space-padded day. Fractional seconds are a compatible
    // extension used by some servers.
    strtime::parse("%e-%b-%Y %H:%M:%S%.f %z", raw.trim_start_matches(' ')).ok()
}

/// Preserves the instant and available precision without consulting local time.
pub(super) fn parse(raw: &str) -> Option<jiff::Timestamp> {
    fields(raw)?.to_timestamp().ok()
}

#[cfg(test)]
mod tests;
