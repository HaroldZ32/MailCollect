//! Bounded iCalendar parsing and export for local interchange and iMIP.

mod input;
mod output;
pub use input::{Component, Method, parse, parse_invite, parse_record, records};
pub use output::{CalendarWriter, reply, serialize};

#[derive(Debug, thiserror::Error)]
#[error("invalid or unsupported iCalendar data")]
pub struct Invalid;
