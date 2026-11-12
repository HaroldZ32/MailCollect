//! Field-leaf vocabulary: the 21 frozen rule fields projected from a message.
//!
//! A rule leaf names one [`RuleField`] and the type of value it compares
//! (`mc_shared::rules::RuleField::kind`). This module turns a mail projection
//! ([`RuleEmail`]) into the typed [`FieldValue`] that
//! [`crate::operators::evaluate`] compares; it contains no comparison logic.
//!
//! The 21 frozen fields and their extraction rules:
//!
//! | field | value |
//! |---|---|
//! | `from` | address, domain and display name of the sender |
//! | `to` / `cc` | each recipient's address and display name |
//! | `subject` / `body` | the subject / plain-text body |
//! | `date` | the sent (default) or received instant |
//! | `listId` / `precedence` / `autoSubmitted` | the same-named header |
//! | `hasAttachments` | the attachment flag |
//! | `attachmentName` / `attachmentMime` | any attachment's file name / MIME type |
//! | `attachmentSize` | any attachment's size in bytes |
//! | `isRead` | the read flag |
//! | `folder` | the folder path |
//! | `account` | the account display name, falling back to its id |
//! | `to.count` / `cc.count` | the number of non-empty addresses |
//! | `recipient.count` | the number of distinct addresses in To ∪ Cc |
//! | `iAmInTo` | whether one of the user's own addresses is in To |
//! | `from.isNoReply` | whether the sender's local part is a bot marker |
//!
//! "Missing" is explicit: the field did not exist on this message, or existed
//! empty. A missing field makes every value comparison `false`, including
//! `notEquals`/`notContains`; only `notExists` is true for it (which is why
//! `NOT(missing leaf)` is true in the tree layer — the leaf does not lie about
//! absence). An invalid date counts as missing, never as "today".
//!
//! `recipient.count` is **To ∪ Cc, deduplicated**: the address is compared
//! case-insensitively after [`crate::normalize::normalize_address`], so the
//! same person addressed in both To and Cc counts once (display-name spelling
//! and letter case do not matter). Two distinct addresses count 2. This is the
//! frozen contract (`packages/shared/src/rules.ts`): a person addressed twice
//! is still one recipient, and user-facing "recipient count >= N" thresholds
//! must not fire on an accident of addressing. The v1.1 reference implementation
//! summed the two lists without de-duplicating; that is a recorded, deliberate
//! deviation (captain ruling, API contract §10 D-list), not a behaviour this
//! port copies.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};

use mc_shared::rules::{DateBasis, RuleField};

use crate::date::candidate_at;
use crate::normalize::{is_no_reply_sender, normalize_address, parse_address};

/// Attachment metadata visible to rules (no bytes; rules never open a file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleAttachment {
    /// File name.
    pub filename: String,
    /// MIME type.
    pub mime_type: String,
    /// Size in bytes.
    pub size: u64,
}

/// The mail projection rule evaluation needs, independent of the store row.
///
/// Every optional field distinguishes "known" from "not fetched": a `None`
/// date, attachment list, read flag or folder means the field is missing, and
/// a missing field is `false` for every value comparison.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleEmail {
    /// Owning account id (also the `account` fallback).
    pub account_id: String,
    /// Sender display name, when present.
    pub from_name: Option<String>,
    /// Sender address.
    pub from_email: String,
    /// `To` recipients as written (`Name <mailbox>` allowed).
    pub to: Vec<String>,
    /// `Cc` recipients as written.
    pub cc: Vec<String>,
    /// Subject.
    pub subject: String,
    /// Plain-text body with quoted history/signature removed.
    pub body_text: String,
    /// RFC 3339 send stamp from the `Date` header (the frozen `date` default).
    pub sent_at: String,
    /// RFC 3339 receive stamp; `None` when the provider reported none.
    pub received_at: Option<String>,
    /// Headers rules may read; keys are matched case-insensitively.
    pub headers: BTreeMap<String, String>,
    /// Explicit attachment flag; when `None`, [`Self::attachments`] decides
    /// presence (`Some(empty)` means "no attachments").
    pub has_attachments: Option<bool>,
    /// Attachment metadata; `None` means "not fetched".
    pub attachments: Option<Vec<RuleAttachment>>,
    /// Read flag; `None` means "unknown".
    pub is_read: Option<bool>,
    /// Folder path; `None` means "unknown".
    pub folder: Option<String>,
    /// Account display name; falls back to [`Self::account_id`].
    pub account: Option<String>,
}

/// Everything field extraction needs besides the message itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldContext {
    /// Every address that belongs to the local user (`iAmInTo`).
    pub user_emails: Vec<String>,
}

impl FieldContext {
    /// Builds a context from the user's own addresses.
    #[must_use]
    pub fn new(user_emails: Vec<String>) -> Self {
        Self { user_emails }
    }

    /// The normalised set of the user's own addresses.
    fn user_addresses(&self) -> BTreeSet<String> {
        self.user_emails
            .iter()
            .map(|address| normalize_address(address))
            .filter(|address| !address.is_empty())
            .collect()
    }
}

/// The typed value a field leaf compares.
///
/// Numbers are `f64` (JSON numbers and byte counts share one total order), so
/// this type is `PartialEq` but not `Eq`.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    /// The field is absent or empty: every value comparison is `false`.
    Missing,
    /// Non-empty candidate strings (multi-candidate fields compare with ANY
    /// semantics for positive operators and ALL for negative ones).
    Text(Vec<String>),
    /// Candidate numbers (attachment sizes, recipient counts).
    Number(Vec<f64>),
    /// The resolved date instant.
    Instant(DateTime<Utc>),
    /// A boolean flag.
    Boolean(bool),
}

impl FieldValue {
    /// Whether the field exists (and is not empty).
    #[must_use]
    pub fn is_present(&self) -> bool {
        !matches!(self, Self::Missing)
    }

    /// The text candidates, or an empty slice for another value kind.
    #[must_use]
    pub fn text(&self) -> &[String] {
        match self {
            Self::Text(values) => values,
            _ => &[],
        }
    }

    /// The number candidates, or an empty slice for another value kind.
    #[must_use]
    pub fn numbers(&self) -> &[f64] {
        match self {
            Self::Number(values) => values,
            _ => &[],
        }
    }

    /// The date instant, when this is a date value.
    #[must_use]
    pub fn instant(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Instant(instant) => Some(*instant),
            _ => None,
        }
    }

    /// The boolean value, when this is a boolean field.
    #[must_use]
    pub fn boolean(&self) -> Option<bool> {
        match self {
            Self::Boolean(value) => Some(*value),
            _ => None,
        }
    }
}

/// A text field keeps its non-blank candidates; all blank candidates mean the
/// field is missing (the frozen "empty string is absent" rule).
fn text_candidates(values: impl IntoIterator<Item = String>) -> FieldValue {
    let kept: Vec<String> = values
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect();
    if kept.is_empty() {
        FieldValue::Missing
    } else {
        FieldValue::Text(kept)
    }
}

/// Case-insensitive header lookup; a missing or blank header is `Missing`.
fn header_candidates(headers: &BTreeMap<String, String>, name: &str) -> FieldValue {
    let wanted = name.to_ascii_lowercase();
    let value = headers
        .iter()
        .find_map(|(key, value)| (key.trim().to_ascii_lowercase() == wanted).then_some(value));
    match value {
        Some(value) => text_candidates([value.clone()]),
        None => FieldValue::Missing,
    }
}

/// Number of non-empty addresses in one recipient list.
fn address_count(recipients: &[String]) -> usize {
    recipients
        .iter()
        .map(|raw| normalize_address(raw))
        .filter(|address| !address.is_empty())
        .count()
}

/// Attachment sizes compare as `f64`; mail sizes are far below 2^53, and the
/// operator only needs a numeric total order.
fn size_value(size: u64) -> f64 {
    size.to_string().parse().unwrap_or(f64::MAX)
}

fn count_value(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}

/// Extracts one field from a message.
///
/// `which` selects the date basis for [`RuleField::Date`] (`None` = the
/// sent/`Date` header with the C3 receive-time fallback); it is ignored for
/// every other field.
///
/// This function is total: every [`RuleField`] is handled and a missing
/// projection is [`FieldValue::Missing`], never an error.
#[must_use]
pub fn extract(
    field: RuleField,
    which: Option<DateBasis>,
    email: &RuleEmail,
    context: &FieldContext,
) -> FieldValue {
    match field {
        RuleField::From => {
            let parsed = parse_address(&email.from_email);
            let display = email
                .from_name
                .as_deref()
                .unwrap_or(parsed.display.as_str())
                .trim()
                .to_owned();
            text_candidates([parsed.address, parsed.domain, display])
        }
        RuleField::To => text_candidates(email.to.iter().flat_map(|raw| {
            let parsed = parse_address(raw);
            [parsed.address, parsed.display]
        })),
        RuleField::Cc => text_candidates(email.cc.iter().flat_map(|raw| {
            let parsed = parse_address(raw);
            [parsed.address, parsed.display]
        })),
        RuleField::Subject => text_candidates([email.subject.clone()]),
        RuleField::Body => text_candidates([email.body_text.clone()]),
        RuleField::Date => {
            let basis = which.unwrap_or(DateBasis::Sent);
            match candidate_at(Some(&email.sent_at), email.received_at.as_deref(), basis) {
                Some(instant) => FieldValue::Instant(instant),
                None => FieldValue::Missing,
            }
        }
        RuleField::ListId => header_candidates(&email.headers, "list-id"),
        RuleField::Precedence => header_candidates(&email.headers, "precedence"),
        RuleField::AutoSubmitted => header_candidates(&email.headers, "auto-submitted"),
        RuleField::HasAttachments => match (&email.has_attachments, &email.attachments) {
            (None, None) => FieldValue::Missing,
            (flag, attachments) => FieldValue::Boolean(
                flag.unwrap_or_else(|| attachments.as_ref().is_some_and(|list| !list.is_empty())),
            ),
        },
        RuleField::AttachmentName => text_candidates(
            email
                .attachments
                .iter()
                .flatten()
                .map(|attachment| attachment.filename.clone()),
        ),
        RuleField::AttachmentMime => text_candidates(
            email
                .attachments
                .iter()
                .flatten()
                .map(|attachment| attachment.mime_type.clone()),
        ),
        RuleField::AttachmentSize => match &email.attachments {
            Some(attachments) if !attachments.is_empty() => {
                FieldValue::Number(attachments.iter().map(|a| size_value(a.size)).collect())
            }
            _ => FieldValue::Missing,
        },
        RuleField::IsRead => email
            .is_read
            .map_or(FieldValue::Missing, FieldValue::Boolean),
        RuleField::Folder => email
            .folder
            .clone()
            .map_or(FieldValue::Missing, |folder| text_candidates([folder])),
        RuleField::Account => {
            let account = email.account.as_deref().unwrap_or(&email.account_id);
            text_candidates([account.to_owned()])
        }
        RuleField::ToCount => FieldValue::Number(vec![count_value(address_count(&email.to))]),
        RuleField::CcCount => FieldValue::Number(vec![count_value(address_count(&email.cc))]),
        RuleField::RecipientCount => {
            let distinct: BTreeSet<String> = email
                .to
                .iter()
                .chain(email.cc.iter())
                .map(|raw| normalize_address(raw))
                .filter(|address| !address.is_empty())
                .collect();
            FieldValue::Number(vec![count_value(distinct.len())])
        }
        RuleField::IAmInTo => {
            let user = context.user_addresses();
            FieldValue::Boolean(email.to.iter().any(|raw| {
                let address = normalize_address(raw);
                !address.is_empty() && user.contains(&address)
            }))
        }
        RuleField::FromIsNoReply => {
            let address = normalize_address(&email.from_email);
            if address.is_empty() {
                FieldValue::Missing
            } else {
                FieldValue::Boolean(is_no_reply_sender(&address))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attachment(filename: &str, mime_type: &str, size: u64) -> RuleAttachment {
        RuleAttachment {
            filename: filename.to_owned(),
            mime_type: mime_type.to_owned(),
            size,
        }
    }

    fn email() -> RuleEmail {
        let mut headers = BTreeMap::new();
        headers.insert("List-Id".to_owned(), "news.example.com".to_owned());
        headers.insert("Precedence".to_owned(), "bulk".to_owned());
        headers.insert("Auto-Submitted".to_owned(), "auto-generated".to_owned());
        RuleEmail {
            account_id: "acc-1".to_owned(),
            from_name: Some("Alice".to_owned()),
            from_email: "Alice <ALICE@Example.COM>".to_owned(),
            to: vec![
                "Me <me@example.com>".to_owned(),
                "bob@example.com".to_owned(),
            ],
            cc: vec!["carol@example.com".to_owned()],
            subject: "Quarterly report".to_owned(),
            body_text: "请在本周五前提交项目计划".to_owned(),
            sent_at: "2026-11-12T09:00:00Z".to_owned(),
            received_at: Some("2026-11-12T09:05:00Z".to_owned()),
            headers,
            has_attachments: Some(true),
            attachments: Some(vec![
                attachment("report.pdf", "application/pdf", 2_000),
                attachment("logo.png", "image/png", 10),
            ]),
            is_read: Some(false),
            folder: Some("INBOX".to_owned()),
            account: Some("Work".to_owned()),
        }
    }

    fn context() -> FieldContext {
        FieldContext::new(vec!["ME@example.com".to_owned()])
    }

    fn extract_field(field: RuleField) -> FieldValue {
        extract(field, None, &email(), &context())
    }

    #[test]
    fn every_field_of_the_frozen_vocabulary_extracts_a_value() {
        for field in RuleField::ALL {
            let value = extract_field(field);
            assert!(
                value.is_present(),
                "the fixture leaves no field missing: {field}"
            );
        }
        assert_eq!(
            RuleField::ALL.len(),
            21,
            "the frozen vocabulary has 21 fields"
        );
    }

    #[test]
    fn from_exposes_address_domain_and_display_name() {
        let value = extract_field(RuleField::From);
        assert_eq!(
            value.text(),
            ["alice@example.com", "example.com", "Alice"],
            "display name, address and domain are all candidates"
        );
    }

    #[test]
    fn recipients_expose_each_address_and_display_name() {
        let to = extract_field(RuleField::To);
        assert_eq!(
            to.text(),
            ["me@example.com", "Me", "bob@example.com"],
            "blank display names are dropped"
        );
        let cc = extract_field(RuleField::Cc);
        assert_eq!(cc.text(), ["carol@example.com"]);
    }

    #[test]
    fn body_and_subject_are_single_candidates() {
        assert_eq!(
            extract_field(RuleField::Subject).text(),
            ["Quarterly report"]
        );
        assert_eq!(
            extract_field(RuleField::Body).text(),
            ["请在本周五前提交项目计划"]
        );
    }

    #[test]
    fn header_fields_are_case_insensitive() {
        assert_eq!(
            extract_field(RuleField::ListId).text(),
            ["news.example.com"]
        );
        assert_eq!(extract_field(RuleField::Precedence).text(), ["bulk"]);
        assert_eq!(
            extract_field(RuleField::AutoSubmitted).text(),
            ["auto-generated"]
        );

        let mut blank = email();
        blank.headers.clear();
        blank.headers.insert("list-id".to_owned(), "   ".to_owned());
        assert_eq!(
            extract(RuleField::ListId, None, &blank, &context()),
            FieldValue::Missing,
            "a blank header is a missing field"
        );
        let mut absent = email();
        absent.headers.clear();
        assert_eq!(
            extract(RuleField::Precedence, None, &absent, &context()),
            FieldValue::Missing
        );
    }

    #[test]
    fn date_uses_the_sent_basis_by_default_and_honours_received() {
        let value = extract_field(RuleField::Date);
        let instant = value.instant().expect("sent date resolves");
        assert_eq!(instant.to_rfc3339(), "2026-11-12T09:00:00+00:00");

        let received = extract(
            RuleField::Date,
            Some(DateBasis::Received),
            &email(),
            &context(),
        );
        assert_eq!(
            received.instant().expect("received").to_rfc3339(),
            "2026-11-12T09:05:00+00:00"
        );

        // The sent basis falls back to the receive time (C3), and an invalid
        // sent stamp counts as missing.
        let mut fallback = email();
        fallback.sent_at = "not-a-date".to_owned();
        let value = extract(
            RuleField::Date,
            Some(DateBasis::Sent),
            &fallback,
            &context(),
        );
        assert_eq!(
            value.instant().expect("fallback").to_rfc3339(),
            "2026-11-12T09:05:00+00:00"
        );
        let mut missing = email();
        missing.received_at = None;
        assert_eq!(
            extract(
                RuleField::Date,
                Some(DateBasis::Received),
                &missing,
                &context()
            ),
            FieldValue::Missing
        );
    }

    #[test]
    fn attachment_fields_read_metadata_only() {
        assert_eq!(
            extract_field(RuleField::AttachmentName).text(),
            ["report.pdf", "logo.png"]
        );
        assert_eq!(
            extract_field(RuleField::AttachmentMime).text(),
            ["application/pdf", "image/png"]
        );
        assert_eq!(
            extract_field(RuleField::AttachmentSize).numbers(),
            [2_000.0, 10.0]
        );
        assert_eq!(
            extract_field(RuleField::HasAttachments).boolean(),
            Some(true)
        );

        let mut none = email();
        none.has_attachments = Some(false);
        none.attachments = Some(Vec::new());
        assert_eq!(
            extract(RuleField::HasAttachments, None, &none, &context()).boolean(),
            Some(false)
        );
        assert_eq!(
            extract(RuleField::AttachmentSize, None, &none, &context()),
            FieldValue::Missing
        );

        let mut unknown = email();
        unknown.has_attachments = None;
        unknown.attachments = None;
        assert_eq!(
            extract(RuleField::HasAttachments, None, &unknown, &context()),
            FieldValue::Missing,
            "unknown is not the same as zero attachments"
        );
    }

    #[test]
    fn flags_folder_and_account_project_their_values() {
        assert_eq!(extract_field(RuleField::IsRead).boolean(), Some(false));
        assert_eq!(extract_field(RuleField::Folder).text(), ["INBOX"]);
        assert_eq!(extract_field(RuleField::Account).text(), ["Work"]);

        let mut no_display_name = email();
        no_display_name.account = None;
        assert_eq!(
            extract(RuleField::Account, None, &no_display_name, &context()).text(),
            ["acc-1"],
            "the account id is the fallback"
        );

        let mut unknown = email();
        unknown.is_read = None;
        unknown.folder = None;
        assert_eq!(
            extract(RuleField::IsRead, None, &unknown, &context()),
            FieldValue::Missing
        );
        assert_eq!(
            extract(RuleField::Folder, None, &unknown, &context()),
            FieldValue::Missing
        );
    }

    #[test]
    fn counts_are_numbers_and_recipient_count_is_distinct() {
        assert_eq!(extract_field(RuleField::ToCount).numbers(), [2.0]);
        assert_eq!(extract_field(RuleField::CcCount).numbers(), [1.0]);
        assert_eq!(
            extract_field(RuleField::RecipientCount).numbers(),
            [3.0],
            "To + Cc is three distinct addresses"
        );

        // The same address in To and Cc is ONE recipient (To ∪ Cc).
        let mut shared = email();
        shared.to = vec!["me@example.com".to_owned()];
        shared.cc = vec!["ME@example.com".to_owned()];
        assert_eq!(
            extract(RuleField::RecipientCount, None, &shared, &context()).numbers(),
            [1.0],
            "one address in both lists counts once, case-insensitively"
        );

        // Distinct addresses are counted normally.
        let mut two_distinct = email();
        two_distinct.to = vec!["alice@example.com".to_owned()];
        two_distinct.cc = vec!["bob@example.com".to_owned()];
        assert_eq!(
            extract(RuleField::RecipientCount, None, &two_distinct, &context()).numbers(),
            [2.0]
        );

        // Display-name-only duplicates fold to the normalised address.
        let mut overlapping = email();
        overlapping.cc = vec![
            "Me <ME@example.com>".to_owned(),
            "carol@example.com".to_owned(),
        ];
        assert_eq!(
            extract(RuleField::RecipientCount, None, &overlapping, &context()).numbers(),
            [3.0],
            "Me <ME@example.com> folds onto me@example.com from To"
        );

        let mut empty = email();
        empty.to.clear();
        empty.cc.clear();
        assert_eq!(
            extract(RuleField::ToCount, None, &empty, &context()).numbers(),
            [0.0],
            "a count of zero is present, not missing"
        );
    }

    #[test]
    fn i_am_in_to_matches_the_users_addresses_case_insensitively() {
        assert_eq!(extract_field(RuleField::IAmInTo).boolean(), Some(true));

        let mut not_me = email();
        not_me.to = vec!["bob@example.com".to_owned()];
        assert_eq!(
            extract(RuleField::IAmInTo, None, &not_me, &context()).boolean(),
            Some(false)
        );
        assert_eq!(
            extract(RuleField::IAmInTo, None, &not_me, &FieldContext::default()).boolean(),
            Some(false),
            "no user addresses means never in To"
        );
    }

    #[test]
    fn no_reply_detection_reads_the_local_part() {
        assert_eq!(
            extract_field(RuleField::FromIsNoReply).boolean(),
            Some(false)
        );

        let mut bot = email();
        bot.from_email = "no-reply@example.com".to_owned();
        assert_eq!(
            extract(RuleField::FromIsNoReply, None, &bot, &context()).boolean(),
            Some(true)
        );

        let mut absent = email();
        absent.from_email = "   ".to_owned();
        assert_eq!(
            extract(RuleField::FromIsNoReply, None, &absent, &context()),
            FieldValue::Missing
        );
    }

    #[test]
    fn empty_string_fields_are_missing_not_empty_candidates() {
        let mut blank = email();
        blank.subject = "   ".to_owned();
        blank.body_text = String::new();
        blank.folder = Some("  ".to_owned());
        for field in [RuleField::Subject, RuleField::Body, RuleField::Folder] {
            assert_eq!(
                extract(field, None, &blank, &context()),
                FieldValue::Missing,
                "{field} must be missing when blank"
            );
        }
    }
}
