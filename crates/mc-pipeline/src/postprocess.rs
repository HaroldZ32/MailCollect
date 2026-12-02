//! Post-processing of extracted fields.
//!
//! The one deterministic, whole-batch rule: mails whose cleaned bodies share a
//! fingerprint **on the same local day** are treated as broadcast for the
//! reminder card and never reach the model (AC-M1-16, C3 "同日同文去重").
//!
//! This replaces v1's per-mail R4 heuristic. A single-mail caller cannot see
//! its siblings, so it never observes this signal — a documented boundary, not
//! a bug.

use std::collections::BTreeMap;

use mc_rules::date::resolve_timezone;
use mc_rules::normalize::nfkc;
use mc_shared::domain::RawEmail;

use crate::strip::clean_body;

/// Audit signal written onto the reminder when the deterministic rule fires.
pub const SAME_DAY_BODY_SIGNAL: &str = "deterministic:same-day-body-hash";

/// Body fingerprint: NFKC, lowercase, zero-width characters removed, runs of
/// whitespace collapsed, FNV-1a (64 bit) rendered as hex.
///
/// The reference uses sha256; the digest is only an in-process bucket key (the
/// stored audit signal is [`SAME_DAY_BODY_SIGNAL`], not the hash), so a
/// dependency-free 64-bit hash is enough and keeps this crate's dependency set
/// frozen. Blank input is `None`: an empty body is not "the same mail".
#[must_use]
pub fn body_fingerprint(text: Option<&str>) -> Option<String> {
    let text = text?;
    if text.trim().is_empty() {
        return None;
    }
    let folded = nfkc(text).to_lowercase();
    let mut normalized = String::with_capacity(folded.len());
    let mut pending_space = false;
    for character in folded.chars() {
        if matches!(character, '\u{200b}'..='\u{200d}' | '\u{feff}') {
            continue;
        }
        if character.is_whitespace() {
            pending_space = !normalized.is_empty();
            continue;
        }
        if pending_space {
            normalized.push(' ');
            pending_space = false;
        }
        normalized.push(character);
    }
    let normalized = normalized.trim();
    if normalized.is_empty() {
        return None;
    }
    Some(fnv1a_hex(normalized.as_bytes()))
}

/// For every email, how many **other** emails share its local day and body
/// fingerprint (`0` = unique). The local day is cut in the profile timezone.
///
/// An unparsable `sent_at` is skipped — the reference cannot bucket it either.
/// An invalid timezone falls back through [`resolve_timezone`] instead of
/// throwing, and the fallback is visible to the caller through that type.
#[must_use]
pub fn count_same_day_duplicate_bodies(
    emails: &[RawEmail],
    timezone: &str,
) -> BTreeMap<String, usize> {
    count_same_day_duplicate_refs(emails.iter(), timezone)
}

pub(crate) fn count_same_day_duplicate_refs<'a>(
    emails: impl Iterator<Item = &'a RawEmail>,
    timezone: &str,
) -> BTreeMap<String, usize> {
    let zone = resolve_timezone(Some(timezone)).timezone;
    let mut buckets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for email in emails {
        let Ok(sent_at) = mc_shared::time::parse_instant(&email.sent_at) else {
            continue;
        };
        let Some(fingerprint) = body_fingerprint(Some(&clean_body(&email.body_text))) else {
            continue;
        };
        let day = zone.to_datetime(sent_at).date();
        buckets
            .entry(format!("{day}|{fingerprint}"))
            .or_default()
            .push(email.id.clone());
    }
    let mut counts = BTreeMap::new();
    for ids in buckets.into_values() {
        let peers = ids.len().saturating_sub(1);
        for id in ids {
            counts.insert(id, peers);
        }
    }
    counts
}

/// Whether the deterministic post-processing classified this email as broadcast
/// (it has at least one same-day, same-body sibling).
#[must_use]
pub fn is_same_day_duplicate(count: Option<usize>) -> bool {
    count.unwrap_or(0) >= 1
}

/// FNV-1a 64 bit, lowercase hex.
fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn email(id: &str, body: &str, sent_at: &str) -> RawEmail {
        RawEmail {
            id: id.to_owned(),
            account_id: "acc-1".to_owned(),
            uid: format!("uid-{id}"),
            message_id: format!("<{id}@example.com>"),
            thread_id: None,
            from_name: None,
            from_email: "sender@example.com".to_owned(),
            to: vec!["me@example.com".to_owned()],
            cc: Vec::new(),
            subject: "主题".to_owned(),
            sent_at: sent_at.to_owned(),
            body_text: body.to_owned(),
            has_attachments: false,
            headers: BTreeMap::new(),
            created_at: "2026-11-04T00:00:00.000Z".to_owned(),
        }
    }

    #[test]
    fn fingerprint_folds_width_case_zero_width_and_whitespace() {
        assert_eq!(
            body_fingerprint(Some("ＡＢＣ  \u{200b}  d")),
            body_fingerprint(Some("abc d"))
        );
        assert_eq!(body_fingerprint(Some("   ")), None);
        assert_eq!(body_fingerprint(None), None);
        assert_eq!(body_fingerprint(Some("\u{200b}\n")), None);
    }

    #[test]
    fn same_day_same_body_counts_peers_and_different_days_do_not() {
        let emails = [
            email("a", "相同的 正文", "2026-11-04T09:00:00+08:00"),
            email("b", "相同的 正文", "2026-11-04T10:00:00+08:00"),
            email("c", "不同的正文", "2026-11-04T11:00:00+08:00"),
            email("d", "相同的 正文", "2026-11-05T09:00:00+08:00"),
        ];
        let counts = count_same_day_duplicate_bodies(&emails, "Asia/Shanghai");
        assert_eq!(counts.get("a"), Some(&1));
        assert_eq!(counts.get("b"), Some(&1));
        assert_eq!(counts.get("c"), Some(&0));
        assert_eq!(counts.get("d"), Some(&0));
    }

    #[test]
    fn days_are_cut_in_the_profile_timezone() {
        let emails = [
            email("x", "同一正文", "2026-11-04T23:30:00+08:00"),
            email("y", "同一正文", "2026-11-05T00:30:00+08:00"),
        ];
        assert_eq!(
            count_same_day_duplicate_bodies(&emails, "Asia/Shanghai").get("x"),
            Some(&0)
        );
        assert_eq!(
            count_same_day_duplicate_bodies(&emails, "UTC").get("x"),
            Some(&1)
        );
    }

    #[test]
    fn empty_bodies_and_invalid_dates_are_not_bucketed() {
        let emails = [
            email("e1", "", "2026-11-04T09:00:00+08:00"),
            email("e2", "", "2026-11-04T10:00:00+08:00"),
            email("e3", "正文", "not a date"),
        ];
        let counts = count_same_day_duplicate_bodies(&emails, "Asia/Shanghai");
        assert!(counts.is_empty(), "{counts:?}");
    }

    #[test]
    fn quoted_history_is_stripped_before_fingerprinting() {
        let base = "同一段正文\n\nOn Mon, Nov 3, 2025 Li wrote:\n> 上一轮";
        let other = "同一段正文\n\nOn Tue, Nov 4, 2025 Li wrote:\n> 另一轮";
        let emails = [
            email("a", base, "2026-11-04T09:00:00+08:00"),
            email("b", other, "2026-11-04T10:00:00+08:00"),
        ];
        let counts = count_same_day_duplicate_bodies(&emails, "Asia/Shanghai");
        assert_eq!(counts.get("a"), Some(&1));
    }

    #[test]
    fn duplicate_predicate_and_signal_name() {
        assert!(!is_same_day_duplicate(None));
        assert!(!is_same_day_duplicate(Some(0)));
        assert!(is_same_day_duplicate(Some(1)));
        assert_eq!(SAME_DAY_BODY_SIGNAL, "deterministic:same-day-body-hash");
    }
}
