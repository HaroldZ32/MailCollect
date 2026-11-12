//! The single mail → rule-email projection used by every evaluation path.
//!
//! `RawEmail` (frozen in `mc_shared::domain`) carries only what synchronisation
//! needs, while the rule vocabulary also promises `date.which = "received"` and
//! the attachment name / MIME / size fields. Those live in the store's
//! `raw_email.received_at` and attachment metadata (name/mime/size only, never
//! bytes), which the sync and recompute paths read and hand over here.
//!
//! Why one function: synchronisation classifies a message when it arrives and
//! the background recompute classifies the same message after a rule change. If
//! the two paths projected differently, their classifications would silently
//! diverge. Both MUST go through [`project_rule_email`].
//!
//! Empty-value semantics: a `None` snapshot/metadata means "not fetched", which
//! the evaluator treats as a missing field (every comparison is `false`), so the
//! projection never guesses. `Some` with an empty attachment list means "known
//! to have no attachments".

use mc_shared::domain::{AttachmentMeta, RawEmail};

use crate::fields::{RuleAttachment, RuleEmail};

/// Per-message state that is not part of the stored raw email.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmailStateSnapshot {
    /// Folder path; `None` means unknown.
    pub folder: Option<String>,
    /// Read flag; `None` means unknown.
    pub is_read: Option<bool>,
}

/// Per-message metadata owned by the store, not by `RawEmail`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmailMetadataSnapshot {
    /// RFC 3339 receive stamp; `None` means the provider reported none.
    pub received_at: Option<String>,
    /// Attachment metadata; `None` means "not fetched" and `Some(empty)` means
    /// "known to have no attachments".
    pub attachments: Option<Vec<AttachmentMeta>>,
}

/// Projects a stored message plus its optional metadata into the rule engine's
/// [`RuleEmail`].
#[must_use]
pub fn project_rule_email(
    raw: &RawEmail,
    state: Option<&EmailStateSnapshot>,
    metadata: Option<&EmailMetadataSnapshot>,
) -> RuleEmail {
    RuleEmail {
        account_id: raw.account_id.clone(),
        from_name: raw.from_name.clone(),
        from_email: raw.from_email.clone(),
        to: raw.to.clone(),
        cc: raw.cc.clone(),
        subject: raw.subject.clone(),
        body_text: raw.body_text.clone(),
        sent_at: raw.sent_at.clone(),
        received_at: metadata.and_then(|metadata| metadata.received_at.clone()),
        headers: raw.headers.clone(),
        has_attachments: Some(raw.has_attachments),
        attachments: metadata.and_then(|metadata| {
            metadata.attachments.as_ref().map(|attachments| {
                attachments
                    .iter()
                    .map(|attachment| RuleAttachment {
                        filename: attachment.filename.clone(),
                        mime_type: attachment.mime_type.clone(),
                        size: attachment.size,
                    })
                    .collect()
            })
        }),
        is_read: state.and_then(|state| state.is_read),
        folder: state.and_then(|state| state.folder.clone()),
        account: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{TimeZone, Utc};
    use mc_shared::rules::{
        DateBasis, FieldLeaf, RuleField, RuleNode, RuleOperator, RuleTree, RuleValue,
    };

    use super::*;
    use crate::date::DateContext;
    use crate::eval::{SemanticAnswers, evaluate_tree};
    use crate::fields::FieldContext;
    use crate::operators::OperatorContext;

    fn raw() -> RawEmail {
        RawEmail {
            id: "mail-1".to_owned(),
            account_id: "acc-1".to_owned(),
            uid: "uid-1".to_owned(),
            message_id: "<id@example.com>".to_owned(),
            thread_id: Some("thread-1".to_owned()),
            from_name: Some("Boss".to_owned()),
            from_email: "boss@example.com".to_owned(),
            to: vec!["me@example.com".to_owned()],
            cc: vec!["cc@example.com".to_owned()],
            subject: "Quarterly report".to_owned(),
            sent_at: "2026-05-20T09:00:00Z".to_owned(),
            body_text: "please review".to_owned(),
            has_attachments: true,
            headers: BTreeMap::from([("List-Id".to_owned(), "<list.example.com>".to_owned())]),
            created_at: "2026-05-20T09:01:00Z".to_owned(),
        }
    }

    fn context() -> OperatorContext {
        OperatorContext::new(
            FieldContext::new(vec!["me@example.com".to_owned()]),
            DateContext::new(
                Utc.with_ymd_and_hms(2026, 5, 20, 12, 0, 0)
                    .single()
                    .expect("instant"),
                chrono_tz::Asia::Shanghai,
            ),
        )
    }

    fn snapshot() -> EmailMetadataSnapshot {
        EmailMetadataSnapshot {
            received_at: Some("2026-05-21T10:00:00Z".to_owned()),
            attachments: Some(vec![
                AttachmentMeta {
                    id: "att-1".to_owned(),
                    filename: "report.pdf".to_owned(),
                    mime_type: "application/pdf".to_owned(),
                    size: 2048,
                },
                AttachmentMeta {
                    id: "att-2".to_owned(),
                    filename: "logo.png".to_owned(),
                    mime_type: "image/png".to_owned(),
                    size: 512,
                },
            ]),
        }
    }

    fn leaf(field: RuleField, op: RuleOperator, value: Option<RuleValue>) -> RuleNode {
        RuleNode::Field(FieldLeaf {
            field,
            op,
            value,
            which: None,
        })
    }

    fn evaluate(email: &RuleEmail, node: RuleNode) -> bool {
        let tree = RuleTree::new(node);
        evaluate_tree(&tree, email, &context(), &SemanticAnswers::empty())
            .expect("evaluation")
            .matched
    }

    #[test]
    fn projects_every_raw_field() {
        let email = project_rule_email(&raw(), None, None);
        assert_eq!(email.account_id, "acc-1");
        assert_eq!(email.from_name.as_deref(), Some("Boss"));
        assert_eq!(email.from_email, "boss@example.com");
        assert_eq!(email.to, vec!["me@example.com"]);
        assert_eq!(email.cc, vec!["cc@example.com"]);
        assert_eq!(email.subject, "Quarterly report");
        assert_eq!(email.body_text, "please review");
        assert_eq!(email.sent_at, "2026-05-20T09:00:00Z");
        assert_eq!(email.has_attachments, Some(true));
        assert_eq!(
            email.headers.get("List-Id").map(String::as_str),
            Some("<list.example.com>")
        );
        assert!(
            email.account.is_none(),
            "extraction falls back to account_id"
        );
    }

    #[test]
    fn unknown_metadata_stays_unknown() {
        let email = project_rule_email(&raw(), None, None);
        assert!(email.received_at.is_none());
        assert!(email.attachments.is_none());
        assert!(email.is_read.is_none());
        assert!(email.folder.is_none());
        assert!(
            !evaluate(
                &email,
                leaf(
                    RuleField::AttachmentName,
                    RuleOperator::Contains,
                    Some(RuleValue::String("pdf".to_owned())),
                )
            ),
            "an unfetched attachment list must not match"
        );
    }

    #[test]
    fn metadata_supplies_received_time_and_attachments() {
        let email = project_rule_email(&raw(), None, Some(&snapshot()));
        assert_eq!(email.received_at.as_deref(), Some("2026-05-21T10:00:00Z"));
        let attachments = email.attachments.as_ref().expect("attachments");
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0].filename, "report.pdf");
        assert_eq!(attachments[0].mime_type, "application/pdf");
        assert_eq!(attachments[0].size, 2048);

        assert!(evaluate(
            &email,
            leaf(
                RuleField::AttachmentName,
                RuleOperator::Contains,
                Some(RuleValue::String("pdf".to_owned())),
            )
        ));
        assert!(evaluate(
            &email,
            leaf(
                RuleField::AttachmentSize,
                RuleOperator::Gt,
                Some(RuleValue::Number(serde_json::Number::from(1024))),
            )
        ));
    }

    #[test]
    fn state_supplies_folder_and_read_flag() {
        let state = EmailStateSnapshot {
            folder: Some("INBOX".to_owned()),
            is_read: Some(true),
        };
        let email = project_rule_email(&raw(), Some(&state), None);
        assert_eq!(email.folder.as_deref(), Some("INBOX"));
        assert_eq!(email.is_read, Some(true));
        assert!(evaluate(
            &email,
            leaf(
                RuleField::Folder,
                RuleOperator::Equals,
                Some(RuleValue::String("inbox".to_owned())),
            )
        ));
        assert!(evaluate(
            &email,
            leaf(RuleField::IsRead, RuleOperator::IsTrue, None)
        ));
    }

    #[test]
    fn account_falls_back_to_the_account_id() {
        let email = project_rule_email(&raw(), None, None);
        assert!(evaluate(
            &email,
            leaf(
                RuleField::Account,
                RuleOperator::Equals,
                Some(RuleValue::String("acc-1".to_owned())),
            )
        ));
    }

    #[test]
    fn a_received_date_rule_uses_the_projected_stamp() {
        let on_day = |which: DateBasis, day: &str| {
            RuleNode::Field(FieldLeaf {
                field: RuleField::Date,
                op: RuleOperator::On,
                value: Some(RuleValue::String(day.to_owned())),
                which: Some(which),
            })
        };

        // sent_at is 2026-05-20 (Shanghai), the projected received stamp is 05-21.
        let email = project_rule_email(&raw(), None, Some(&snapshot()));
        assert!(evaluate(&email, on_day(DateBasis::Sent, "2026-05-20")));
        assert!(!evaluate(&email, on_day(DateBasis::Sent, "2026-05-21")));
        assert!(evaluate(&email, on_day(DateBasis::Received, "2026-05-21")));
        assert!(!evaluate(&email, on_day(DateBasis::Received, "2026-05-20")));

        let without = project_rule_email(&raw(), None, None);
        assert!(
            !evaluate(&without, on_day(DateBasis::Received, "2026-05-21")),
            "an unfetched receive stamp is a missing field"
        );
    }
}
