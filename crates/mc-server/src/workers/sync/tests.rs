use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use mc_mail::{
    errors::MailError,
    types::{
        FetchOptions, FetchResult, FolderInfo, FolderRole, MailFuture, MailProvider, MailSource,
        RawEmail, SyncCursor, VerifyOutcome, WatchCallback, WatchHandle,
    },
};
use mc_shared::{
    api::CreateAccountInput,
    domain::{MailProvider as AccountProvider, SyncPhase, SyncProgress},
    events::ServerEvent,
};
use mc_store::{
    crypto::SecretKey,
    repos::{accounts, mail, sync_cursors},
};
use tokio::sync::{Notify, broadcast::Receiver};

use crate::{
    app::test_support::state,
    state::{AppState, EventEnvelope},
    workers,
};

#[derive(Default)]
pub(crate) struct FakeImap {
    inbox_calls: Mutex<Vec<Option<String>>>,
    subscription: Mutex<Option<WatchCallback>>,
    disconnect: Mutex<Option<WatchCallback>>,
    arrivals: AtomicU32,
    watching: Notify,
    stopped: Arc<Notify>,
    broken_folder: bool,
}

impl MailSource for FakeImap {
    fn provider(&self) -> MailProvider {
        MailProvider::Imap
    }

    fn verify<'a>(&'a self) -> MailFuture<'a, VerifyOutcome> {
        Box::pin(async { Ok(VerifyOutcome::new("local fixture")) })
    }

    fn fetch<'a>(&'a self, options: FetchOptions) -> MailFuture<'a, FetchResult> {
        Box::pin(async move {
            if options.folder_id.as_deref() == Some("Broken") {
                return Err(MailError::network(
                    "fixture-secret should stay out of events",
                ));
            }
            let since = options.since.map(|cursor| cursor.value);
            self.inbox_calls.lock().expect("calls").push(since.clone());
            let arrivals = self.arrivals.load(Ordering::Relaxed);
            let (sequence, more) = match since.as_deref() {
                None => (1, true),
                Some("7:1") => (2, arrivals > 0),
                Some("7:2") if arrivals > 0 => (3, false),
                Some(value) => {
                    return Ok(FetchResult {
                        cursor: Some(SyncCursor::new(value)),
                        ..FetchResult::default()
                    });
                }
            };
            Ok(FetchResult {
                emails: vec![RawEmail {
                    uid: sequence.to_string(),
                    message_id: format!("msg{sequence}@example.test"),
                    thread_id: None,
                    from_name: None,
                    from_email: "sender@example.test".into(),
                    to: vec!["user@example.test".into()],
                    cc: Vec::new(),
                    subject: format!("Fixture {sequence}"),
                    sent_at: mc_shared::time::parse_instant("2026-11-12T10:00:00Z").expect("date"),
                    body_text: format!("User please deliver fixture {sequence}."),
                    has_attachments: false,
                    headers: BTreeMap::new(),
                }],
                cursor: Some(SyncCursor::new(format!("7:{sequence}"))),
                has_more: more,
                ..FetchResult::default()
            })
        })
    }

    fn list_folders<'a>(&'a self) -> MailFuture<'a, Vec<FolderInfo>> {
        Box::pin(async move {
            let mut folders = vec![FolderInfo {
                id: "INBOX".into(),
                name: "INBOX".into(),
                role: FolderRole::Inbox,
                unread_count: 2 + self.arrivals.load(Ordering::Relaxed),
            }];
            if self.broken_folder {
                folders.insert(
                    0,
                    FolderInfo {
                        id: "Broken".into(),
                        name: "Broken".into(),
                        role: FolderRole::Other,
                        unread_count: 0,
                    },
                );
            }
            Ok(folders)
        })
    }

    fn close<'a>(&'a self) -> MailFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn watch_supervised<'a>(
        &'a self,
        callback: WatchCallback,
        on_lost: WatchCallback,
    ) -> MailFuture<'a, Option<WatchHandle>> {
        *self.disconnect.lock().expect("disconnect callback") = Some(on_lost);
        self.watch(callback)
    }

    fn watch<'a>(&'a self, callback: WatchCallback) -> MailFuture<'a, Option<WatchHandle>> {
        Box::pin(async move {
            *self.subscription.lock().expect("watch callback") = Some(callback);
            self.watching.notify_one();
            let stopped = Arc::clone(&self.stopped);
            Ok(Some(WatchHandle::new(move || stopped.notify_one())))
        })
    }
}

pub(crate) fn seed(state: &AppState) -> String {
    let key = SecretKey::generate().expect("key");
    let input = CreateAccountInput {
        provider: AccountProvider::Imap,
        label: "fixture".into(),
        email: "user@example.test".into(),
        config: BTreeMap::new(),
        secret: "fixture-secret".into(),
        send: None,
    };
    state
        .db
        .transaction(|tx| accounts::create(tx, &key, &input))
        .expect("account")
        .account
        .id
}

mod background;

async fn completed(events: &mut Receiver<Arc<EventEnvelope>>, account: &str) -> Vec<SyncProgress> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut phases = Vec::new();
        loop {
            let event = events.recv().await.expect("event");
            if let ServerEvent::Sync(progress) = event.event()
                && progress.account_id == account
            {
                phases.push(progress.clone());
                if progress.phase == SyncPhase::Done {
                    return phases;
                }
            }
        }
    })
    .await
    .expect("sync finished")
}

#[tokio::test]
async fn startup_sync_idle_wake_full_sync_and_shutdown_share_the_cursor() {
    let state = state();
    let account = seed(&state);
    let source = Arc::new(FakeImap::default());
    state.services.install_mail_source(&account, source.clone());
    let mut events = state.events.subscribe();
    let tasks = workers::start(&state).expect("start workers");
    let startup = completed(&mut events, &account).await;
    assert_eq!(startup.first().expect("connect").phase, SyncPhase::Connect);
    assert_eq!(startup.last().expect("done").stored, 2);
    tokio::time::timeout(Duration::from_secs(3), source.watching.notified())
        .await
        .expect("IDLE registered");
    source
        .subscription
        .lock()
        .expect("watch")
        .as_ref()
        .expect("callback")();
    let idle = completed(&mut events, &account).await;
    assert_eq!(idle.last().expect("done").stored, 0);
    workers::queue_sync(&state, account.clone(), true).expect("queue full sync");
    let full = completed(&mut events, &account).await;
    assert_eq!(full.last().expect("done").fetched, 2);
    assert_eq!(full.last().expect("done").stored, 0);
    assert_eq!(
        *source.inbox_calls.lock().expect("calls"),
        [
            None,
            Some("7:1".into()),
            Some("7:2".into()),
            None,
            Some("7:1".into())
        ]
    );
    let cursor = state
        .db
        .read(|conn| sync_cursors::get(conn, &account, "INBOX"))
        .expect("cursor");
    assert_eq!(cursor.as_deref(), Some("7:2"));
    let page = state
        .db
        .read(|conn| mail::list(conn, &mail::MessageFilter::default()))
        .expect("messages");
    assert_eq!(page.items.len(), 2);
    state.shutdown.send_replace(true);
    workers::stop(tasks).await;
    tokio::time::timeout(Duration::from_secs(3), source.stopped.notified())
        .await
        .expect("IDLE stopped");
}

#[tokio::test]
async fn one_bad_scope_cannot_drop_other_folders_or_leak_its_error() {
    let state = state();
    let account = seed(&state);
    let mut events = state.events.subscribe();
    let source = FakeImap {
        broken_folder: true,
        ..FakeImap::default()
    };
    assert!(!super::run(&state, &source, &account, false).await);
    let phases = completed(&mut events, &account).await;
    let failure = phases
        .iter()
        .find(|phase| phase.phase == SyncPhase::Error)
        .expect("scope error");
    assert!(
        !failure
            .message
            .as_deref()
            .expect("safe error")
            .contains("fixture-secret")
    );
    assert_eq!(phases.last().expect("done").stored, 2);
    assert!(
        phases
            .windows(2)
            .all(|pair| pair[0].stored <= pair[1].stored && pair[0].fetched <= pair[1].fetched)
    );
    let missing = state
        .db
        .read(|conn| sync_cursors::get(conn, &account, "Broken"))
        .expect("cursor");
    assert!(missing.is_none());
}

#[tokio::test]
async fn failed_cursor_write_rolls_back_reply_threads_messages_and_logs() {
    use mc_store::{change_log, repos::threads};

    let state = state();
    let account = seed(&state);
    let source = FakeImap::default();
    let mut scopes = super::load_scopes(&state, &source, &account)
        .await
        .expect("folders");
    let scope = scopes.pop().expect("Inbox");
    let mut page = source
        .fetch(FetchOptions::default())
        .await
        .expect("first page");
    let email = &mut page.emails[0];
    email.thread_id = Some("root@example.test".to_owned());
    email
        .headers
        .insert("in-reply-to".into(), "<root@example.test>".into());
    email
        .headers
        .insert("reply-to".into(), "Review Desk <reply@example.test>".into());

    let before = state
        .db
        .read(change_log::latest_seq)
        .expect("change log head");
    state
        .db
        .transaction(|tx| {
            tx.execute_batch(
                "CREATE TEMP TRIGGER fixture_cursor_error BEFORE INSERT ON sync_cursors
            BEGIN SELECT RAISE(ABORT, 'fixture cursor write error'); END;",
            )?;
            Ok(())
        })
        .expect("fixture cursor failure");
    let mut progress = super::Progress {
        state: &state,
        account_id: &account,
        fetched: 1,
        stored: 0,
        observation: None,
    };
    assert!(
        progress
            .store_page(MailProvider::Imap, &scope, page.clone(), false)
            .is_err()
    );
    state
        .db
        .read(|conn| {
            assert!(threads::list(conn, Some(&account), None)?.is_empty());
            assert!(
                mail::list(conn, &mail::MessageFilter::default())?
                    .items
                    .is_empty()
            );
            assert!(sync_cursors::get(conn, &account, &scope.path)?.is_none());
            assert_eq!(change_log::latest_seq(conn)?, before);
            Ok(())
        })
        .expect("rolled-back page");

    state
        .db
        .transaction(|tx| {
            tx.execute_batch("DROP TRIGGER fixture_cursor_error")?;
            Ok(())
        })
        .expect("restore fixture cursor writes");
    progress
        .store_page(MailProvider::Imap, &scope, page, false)
        .expect("retry same page");
    state
        .db
        .read(|conn| {
            let thread =
                threads::find_by_root(conn, &account, "root@example.test")?.expect("RFC thread");
            assert_eq!(thread.message_count, 1);
            let messages = mail::list(conn, &mail::MessageFilter::default())?;
            let stored = mail::get(conn, &messages.items[0].id)?.expect("stored reply");
            assert_eq!(stored.reply_to, ["reply@example.test"]);
            assert!(!stored.headers.contains_key("reply-to"));
            assert_eq!(
                sync_cursors::get(conn, &account, &scope.path)?.as_deref(),
                Some("7:1")
            );
            let changes = change_log::entries_since(conn, before, 10)?;
            for entity in ["threads", "messages", "sync_cursors"] {
                assert!(changes.iter().any(|change| change.entity == entity));
            }
            Ok(())
        })
        .expect("committed retry");
}
