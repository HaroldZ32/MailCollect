//! RFC 1939 wire parsing: status replies, `UIDL` listings and the dedupe
//! cursor.
//!
//! Everything here is pure: no socket, no clock, no secret. The socket layer
//! ([`super::client`]) hands over the bytes it read and gets back values it can
//! reason about, which is what makes the dedupe rules testable without a
//! server.
//!
//! ## Dedupe is a UIDL set, never a message number
//!
//! POP3 message numbers are positions, not identities: the moment a message is
//! deleted from the mailbox every later number shifts down. RFC 1939's `UIDL`
//! is the only persistent per-message identifier, so the cursor is the set of
//! UIDLs already imported — `v1:["<uidl>",…]` — and every pass lists the whole
//! mailbox, fetching only what is not in the set. That costs a cursor that
//! grows with the mailbox and buys "no duplicates and no gaps after a delete or
//! a renumbering", which is the whole of AC-M1-05's dedupe clause.
//!
//! The `v1:`/JSON spelling is the v1.1 format verbatim, so a cursor persisted by
//! the previous implementation still parses.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::types::SyncCursor;

/// Cursor version prefix; an unparsable value is treated as "first sync".
pub const CURSOR_PREFIX: &str = "v1:";

/// One `UIDL` row: the current message number and its persistent identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UidlEntry {
    /// Message number, valid only for the session that listed it.
    pub message_number: u32,
    /// Persistent unique identifier (RFC 1939 `UIDL`).
    pub uidl: String,
}

/// A one-line server reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// `+OK …`; the text after the token.
    Ok(String),
    /// `-ERR …`; the text after the token.
    Err(String),
}

/// Parse one status line; `None` when the line is neither `+OK` nor `-ERR`.
///
/// `None` is a protocol violation, not a refusal: the caller reports it as an
/// unrecognised response instead of pretending the server rejected the
/// credentials.
#[must_use]
pub fn parse_status(line: &[u8]) -> Option<Status> {
    let text = String::from_utf8_lossy(trim_line(line));
    let body = text.trim();
    if let Some(rest) = strip_token(body, "+OK") {
        Some(Status::Ok(rest.to_owned()))
    } else {
        strip_token(body, "-ERR").map(|rest| Status::Err(rest.to_owned()))
    }
}

/// Strip `token` and one following space from `text`.
fn strip_token<'a>(text: &'a str, token: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(token)?;
    // `+OKAY` is not `+OK`: the protocol token ends at a space or the line end.
    if rest.is_empty() {
        return Some("");
    }
    rest.strip_prefix(' ').map(str::trim_start)
}

/// Drop a trailing `\r\n`/`\n` from a wire line.
#[must_use]
pub fn trim_line(line: &[u8]) -> &[u8] {
    let without_lf = line.strip_suffix(b"\n").unwrap_or(line);
    without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
}

/// The message count from a `STAT` reply (`"+OK 3 12345"` → `3`).
#[must_use]
pub fn stat_count(text: &str) -> Option<u32> {
    text.split_whitespace().next()?.parse().ok()
}

/// Parse a whole multi-line `UIDL` payload (the bytes between the `+OK` line
/// and the terminating `.`).
///
/// Damaged rows are skipped rather than failing the pass: one malformed line
/// must not hide the other messages. A row is kept when its number is a positive
/// integer and its UIDL is non-empty.
///
/// A unique-id is any printable ASCII (RFC 1939 §7), dots included — a filter
/// would silently drop such a message from every pass, so there is none. The
/// multi-line reader stops on the line that is exactly `.`, which a listing row
/// (`<number> <uidl>`) can never be.
#[must_use]
pub fn uidl_entries(payload: &[u8]) -> Vec<UidlEntry> {
    let mut entries = Vec::new();
    for line in payload.split(|byte| *byte == b'\n') {
        let line = trim_line(line);
        if line.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(line);
        let mut fields = text.split_whitespace();
        let (Some(number), Some(uidl)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Ok(number) = number.parse::<u32>() else {
            continue;
        };
        let uidl = uidl.trim();
        if number == 0 || uidl.is_empty() {
            continue;
        }
        entries.push(UidlEntry {
            message_number: number,
            uidl: uidl.to_owned(),
        });
    }
    entries
}

/// Undo RFC 1939 byte-stuffing on one payload line: a leading `..` means the
/// line really began with `.`.
#[must_use]
pub fn unstuff_line(line: &[u8]) -> &[u8] {
    if line.starts_with(b"..") {
        &line[1..]
    } else {
        line
    }
}

/// Serialise the seen-UIDL set into a cursor value.
///
/// A `BTreeSet` is already ordered, so the same mailbox always yields the same
/// cursor string — a rewrite with no change is not a new cursor.
#[must_use]
pub fn encode_cursor(seen: &BTreeSet<String>) -> String {
    let items: Vec<&str> = seen.iter().map(String::as_str).collect();
    format!("{CURSOR_PREFIX}{}", json!(items))
}

/// Read the seen-UIDL set back out of a cursor.
///
/// Anything unrecognised (absent, wrong prefix, invalid JSON, non-string items)
/// yields an empty set: a first sync re-reads the mailbox, which is the safe
/// direction — a UIDL is never fetched twice within one pass, the store's remote
/// key dedupes the write, and the alternative (guessing a set) would silently
/// skip mail.
#[must_use]
pub fn decode_cursor(cursor: Option<&SyncCursor>) -> BTreeSet<String> {
    let Some(cursor) = cursor else {
        return BTreeSet::new();
    };
    let Some(body) = cursor.as_str().strip_prefix(CURSOR_PREFIX) else {
        return BTreeSet::new();
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(body) else {
        return BTreeSet::new();
    };
    items
        .into_iter()
        .filter_map(|item| match item {
            Value::String(text) if !text.is_empty() => Some(text),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines_parse_and_reject_unknown_tokens() {
        assert_eq!(
            parse_status(b"+OK POP3 ready\r\n"),
            Some(Status::Ok("POP3 ready".to_owned()))
        );
        assert_eq!(parse_status(b"+OK"), Some(Status::Ok(String::new())));
        assert_eq!(
            parse_status(b"-ERR [AUTH] invalid credentials\r\n"),
            Some(Status::Err("[AUTH] invalid credentials".to_owned()))
        );
        // Neither token: a protocol violation, never a refusal.
        assert_eq!(parse_status(b"OK ready\r\n"), None);
        assert_eq!(parse_status(b"+OKAY nothing\r\n"), None);
        assert_eq!(parse_status(b""), None);
    }

    #[test]
    fn stat_count_reads_only_the_first_field() {
        assert_eq!(stat_count("12 34567"), Some(12));
        assert_eq!(stat_count("0 0"), Some(0));
        assert_eq!(stat_count(""), None);
        assert_eq!(stat_count("not a number"), None);
    }

    #[test]
    fn uidl_listing_skips_damaged_rows_but_keeps_dots() {
        // RFC 1939 §7 allows any printable ASCII in a unique-id: `a.b` and `.`
        // are legal and must not be filtered away (F1).
        let payload = b"1 AAA\r\n2 a.b\r\nnot-a-row\r\n0 ZERO\r\n3 .\r\n4 CCC\r\n";
        let entries = uidl_entries(payload);
        assert_eq!(
            entries,
            vec![
                UidlEntry {
                    message_number: 1,
                    uidl: "AAA".to_owned()
                },
                UidlEntry {
                    message_number: 2,
                    uidl: "a.b".to_owned()
                },
                UidlEntry {
                    message_number: 3,
                    uidl: ".".to_owned()
                },
                UidlEntry {
                    message_number: 4,
                    uidl: "CCC".to_owned()
                },
            ]
        );
    }

    #[test]
    fn stuffing_is_removed_once() {
        assert_eq!(unstuff_line(b"..hidden dot\r\n"), b".hidden dot\r\n");
        assert_eq!(unstuff_line(b"...two dots\r\n"), b"..two dots\r\n");
        assert_eq!(unstuff_line(b"normal\r\n"), b"normal\r\n");
        assert_eq!(unstuff_line(b"..\r\n"), b".\r\n");
    }

    #[test]
    fn cursor_round_trips_and_is_stable() {
        let mut seen = BTreeSet::new();
        seen.insert("uid-b".to_owned());
        seen.insert("uid-a".to_owned());
        let first = encode_cursor(&seen);
        assert_eq!(first, "v1:[\"uid-a\",\"uid-b\"]");
        assert_eq!(encode_cursor(&seen), first);
        assert_eq!(
            decode_cursor(Some(&SyncCursor::new(first))),
            seen,
            "the set survives a write/read cycle"
        );
    }

    #[test]
    fn unreadable_cursors_mean_first_sync() {
        for raw in [
            "",
            "v2:[\"uid-a\"]",
            "v1:not json",
            "v1:{\"uid\":true}",
            "v1:[1,2]",
        ] {
            assert!(
                decode_cursor(Some(&SyncCursor::new(raw))).is_empty(),
                "{raw:?} must decode to an empty set"
            );
        }
        assert!(decode_cursor(None).is_empty());
    }
}
