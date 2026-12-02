use super::*;

fn email(account: &str, id: &str, notify: Option<bool>) -> EmailEventData {
    EmailEventData {
        id: id.into(),
        account_id: account.into(),
        subject: format!("Subject {id}"),
        from_name: Some("发送者".into()),
        from_email: Some("sender@example.test".into()),
        notify,
    }
}

#[test]
fn same_account_bursts_coalesce_and_cross_account_ids_are_independent() {
    let mut queue = Queue::default();
    let first = queue
        .offer(email("a", "1", Some(true)), true)
        .expect("first timer");
    assert!(queue.offer(email("a", "1", Some(true)), true).is_none());
    assert!(queue.offer(email("a", "2", Some(true)), true).is_none());
    let other = queue
        .offer(email("b", "1", Some(true)), true)
        .expect("other timer");
    let batch = queue.flush(&first).expect("first batch");
    assert_eq!(batch.count, 2);
    assert_eq!(batch.sender, "发送者");
    assert_eq!(batch.subject, "Subject 2");
    assert_eq!(
        batch.latest,
        Target {
            account_id: "a".into(),
            message_id: "2".into()
        }
    );
    assert_eq!(queue.flush(&other).expect("other batch").count, 1);
}

#[test]
fn desktop_body_and_button_actions_activate_but_dismissal_does_not() {
    assert!(activation(&NotificationResponse::Default));
    assert!(activation(&NotificationResponse::Action("default".into())));
    assert!(activation(&NotificationResponse::Action("打开邮件".into())));
    assert!(!activation(&NotificationResponse::Closed(
        notify_rust::CloseReason::Dismissed
    )));
    assert!(!activation(&NotificationResponse::Action("other".into())));
}

#[test]
fn account_changes_cancel_only_its_queued_notification() {
    let mut queue = Queue::default();
    let disabled = queue
        .offer(email("disabled", "1", Some(true)), true)
        .expect("first account");
    let active = queue
        .offer(email("active", "1", Some(true)), true)
        .expect("second account");
    queue.cancel_account("disabled");
    assert!(queue.flush(&disabled).is_none());
    assert!(
        queue
            .offer(email("disabled", "1", Some(true)), true)
            .is_none()
    );
    assert!(queue.flush(&active).is_some());
}

#[test]
fn replay_backfill_preferences_and_stale_timers_cannot_post() {
    let mut queue = Queue::default();
    assert!(
        queue
            .offer(email("a", "replay", Some(false)), true)
            .is_none()
    );
    assert!(queue.offer(email("a", "backfill", None), true).is_none());
    let first = queue
        .offer(email("a", "1", Some(true)), true)
        .expect("first timer");
    queue.cancel_pending();
    assert!(queue.offer(email("a", "2", Some(true)), false).is_none());
    assert!(queue.offer(email("a", "2", Some(true)), true).is_none());
    let next = queue
        .offer(email("a", "3", Some(true)), true)
        .expect("next timer");
    assert!(queue.flush(&first).is_none());
    assert_eq!(
        queue
            .flush(&next)
            .expect("new generation")
            .latest
            .message_id,
        "3"
    );
}
