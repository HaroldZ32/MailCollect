use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use mc_mail::{errors::MailError, types::MessageRef};
use mc_shared::domain::{Folder, FolderRole};
use mc_store::{
    change_log,
    repos::{folders, junk, mail},
};
use serde_json::json;

use super::fixture::{Fake, STAMP, Server};

fn add_junk(server: &Server) {
    server
        .state
        .db
        .transaction(|tx| {
            for account in ["work", "home"] {
                folders::upsert(
                    tx,
                    &Folder {
                        account_id: account.to_owned(),
                        path: "Junk Mail".to_owned(),
                        role: FolderRole::Junk,
                        unread: 0,
                    },
                )?;
            }
            Ok(())
        })
        .expect("junk folders");
}

fn head(server: &Server) -> i64 {
    server.state.db.read(change_log::latest_seq).expect("head")
}

fn state(server: &Server, id: &str) -> (String, bool, Option<bool>) {
    server
        .state
        .db
        .read(|conn| {
            let message = mail::detail(conn, id)?.expect("message");
            Ok((
                message.folder.expect("folder"),
                message.message.is_junk,
                junk::manual(conn, id)?,
            ))
        })
        .expect("persisted state")
}

async fn spam(server: &Server, id: &str, desired: bool) -> super::fixture::Response {
    server
        .call(
            "PATCH",
            &format!("/api/messages/{id}/spam"),
            &json!({"isJunk":desired}).to_string(),
        )
        .await
}

#[tokio::test]
async fn junk_routes_keep_the_existing_bearer_boundary() {
    use crate::app::test_support::TestServer;
    let server = TestServer::start().await;
    for (method, path) in [
        ("PATCH", "/api/messages/a/spam"),
        ("POST", "/api/senders/block"),
        ("DELETE", "/api/senders/block"),
        ("GET", "/api/settings/junk-rules"),
        ("PUT", "/api/settings/junk-rules"),
    ] {
        let response = server.call(method, path, None, None).await;
        assert_eq!(response.status, 401, "{method} {path}");
        assert_eq!(response.json()["error"]["code"], "unauthorized");
    }
}

#[tokio::test]
async fn manual_junk_moves_both_ways_updates_unread_and_repetitions_are_noops() {
    let fake = Arc::new(Fake {
        moved: Some(MessageRef::new("99")),
        ..Fake::default()
    });
    let server = Server::start(Arc::clone(&fake)).await;
    spam(&server, "a", true)
        .await
        .assert_error(409, "invalid_input");
    add_junk(&server);
    server
        .call("PATCH", "/api/messages/a/spam", "{}")
        .await
        .assert_error(400, "invalid_input");
    spam(&server, "missing", true)
        .await
        .assert_error(404, "not_found");
    let first = spam(&server, "a", true).await;
    assert_eq!(first.status, 200);
    assert_eq!(
        first.json(),
        json!({"ok":true,"isJunk":true,"folder":"Junk Mail","warning":null})
    );
    assert_eq!(state(&server, "a"), ("Junk Mail".into(), true, Some(true)));
    assert_eq!(
        server
            .call("GET", "/api/messages?accountId=work&folder=junk", "")
            .await
            .json()["items"][0]["isJunk"],
        true
    );
    let same = head(&server);
    assert_eq!(spam(&server, "a", true).await.status, 200);
    assert_eq!(head(&server), same);
    let inbox = server
        .state
        .db
        .read(|conn| folders::get(conn, "work", "INBOX"))
        .expect("read")
        .expect("inbox");
    assert_eq!(inbox.unread, 1);
    assert_eq!(spam(&server, "a", false).await.json()["folder"], "INBOX");
    assert_eq!(state(&server, "a"), ("INBOX".into(), false, Some(false)));
    let cleared = head(&server);
    assert_eq!(spam(&server, "a", false).await.status, 200);
    assert_eq!(head(&server), cleared);
    assert_eq!(
        *fake.operation.lock().expect("operations"),
        ["move:Junk Mail", "move:INBOX"]
    );
    assert_eq!(state(&server, "d"), ("INBOX".into(), false, None));
}

#[tokio::test]
async fn definite_remote_failure_and_local_transaction_failure_leave_no_partial_state() {
    let fake = Arc::new(Fake {
        error: Some(MailError::protocol("fixture rejection")),
        ..Fake::default()
    });
    let server = Server::start(Arc::clone(&fake)).await;
    add_junk(&server);
    let before = head(&server);
    spam(&server, "a", true)
        .await
        .assert_error(502, "upstream_error");
    assert_eq!(head(&server), before);
    assert_eq!(state(&server, "a"), ("INBOX".into(), false, None));
    assert_eq!(fake.operation.lock().expect("operation").len(), 1);

    server
        .state
        .services
        .install_mail_source("work", Arc::new(Fake::default()));
    server
        .state
        .db
        .transaction(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER reject_override BEFORE INSERT ON junk_overrides
            BEGIN SELECT RAISE(ABORT, 'fixture rollback'); END;",
            )?;
            Ok(())
        })
        .expect("trigger for transaction failure");
    spam(&server, "a", true).await.assert_error(500, "internal");
    assert_eq!(head(&server), before);
    assert_eq!(state(&server, "a"), ("INBOX".into(), false, None));
}

#[tokio::test]
async fn block_and_rule_sets_are_idempotent_and_deleted_rules_are_removed() {
    let server = Server::start(Arc::new(Fake::default())).await;
    assert_eq!(
        server
            .call("GET", "/api/settings/junk-rules", "")
            .await
            .json(),
        json!({"ruleIds":[]})
    );
    let request = r#"{"accountId":"work","email":" ALICE@example.test "}"#;
    assert_eq!(
        server
            .call("POST", "/api/senders/block", request)
            .await
            .status,
        200
    );
    let same = head(&server);
    assert_eq!(
        server
            .call("POST", "/api/senders/block", request)
            .await
            .status,
        200
    );
    assert_eq!(head(&server), same);
    assert_eq!(
        server.call("GET", "/api/messages/a", "").await.json()["senderBlocked"],
        true
    );
    assert_eq!(
        server.call("GET", "/api/messages/d", "").await.json()["senderBlocked"],
        false
    );
    server
        .call(
            "DELETE",
            "/api/senders/block?accountId=unknown&email=alice%40example.test",
            "",
        )
        .await
        .assert_error(404, "not_found");
    let delete = "/api/senders/block?accountId=work&email=ALICE%40example.test";
    assert_eq!(server.call("DELETE", delete, "").await.status, 200);
    let same = head(&server);
    assert_eq!(server.call("DELETE", delete, "").await.status, 200);
    assert_eq!(head(&server), same);

    let rule = server.call("POST", "/api/rules", r#"{"name":"Invoice match","categoryId":"cat-a","tree":{"kind":"field","field":"subject","op":"contains","value":"Invoice"}}"#).await;
    assert_eq!(rule.status, 201);
    let rule_id = rule.json()["rule"]["id"].as_str().expect("id").to_owned();
    let policy = json!({"ruleIds":[rule_id,rule_id]}).to_string();
    let first = server
        .call("PUT", "/api/settings/junk-rules", &policy)
        .await;
    assert_eq!(first.status, 200);
    assert_eq!(first.json(), json!({"ruleIds":[rule_id]}));
    let same = head(&server);
    assert_eq!(
        server
            .call("PUT", "/api/settings/junk-rules", &policy)
            .await
            .status,
        200
    );
    server
        .call(
            "PUT",
            "/api/settings/junk-rules",
            r#"{"ruleIds":["missing"]}"#,
        )
        .await
        .assert_error(404, "not_found");
    assert_eq!(head(&server), same);
    server.state.db.transaction(|tx| {
        tx.execute("INSERT INTO rules(id, name, category_id, tree_json, created_at, updated_at) VALUES ('task-only', 'Task scope', 'cat-a', ?1, ?2, ?2)",
            (r#"{"version":2,"scope":"task","root":{}}"#, STAMP))?;
        Ok(())
    }).expect("task fixture");
    server
        .call(
            "PUT",
            "/api/settings/junk-rules",
            r#"{"ruleIds":["task-only"]}"#,
        )
        .await
        .assert_error(400, "invalid_input");
    assert_eq!(
        server
            .call("DELETE", &format!("/api/rules/{rule_id}"), "")
            .await
            .status,
        200
    );
    assert_eq!(
        server
            .call("GET", "/api/settings/junk-rules", "")
            .await
            .json(),
        json!({"ruleIds":[]})
    );
}

#[tokio::test]
async fn unsupported_move_can_be_locally_reversed_without_reissuing_an_imap_command() {
    let fake = Arc::new(Fake {
        error: Some(MailError::unsupported("move", "fixture no move")),
        ..Fake::default()
    });
    let server = Server::start(Arc::clone(&fake)).await;
    add_junk(&server);
    let moved = spam(&server, "a", true).await;
    assert_eq!(moved.status, 200);
    assert!(moved.json()["warning"].is_string());
    let undone = spam(&server, "a", false).await;
    assert_eq!(undone.status, 200);
    assert!(undone.json()["warning"].is_string());
    assert_eq!(state(&server, "a"), ("INBOX".into(), false, Some(false)));
    assert_eq!(
        *fake.operation.lock().expect("operations"),
        ["move:Junk Mail"]
    );
}

#[tokio::test]
async fn uncertain_move_does_not_retry_until_provider_confirms_the_source() {
    let disconnected = Arc::new(Fake {
        error: Some(MailError::network("fixture disconnect")),
        ..Fake::default()
    });
    let server = Server::start(Arc::clone(&disconnected)).await;
    add_junk(&server);
    let before = head(&server);
    spam(&server, "a", true)
        .await
        .assert_error(502, "upstream_error");
    spam(&server, "a", true)
        .await
        .assert_error(502, "upstream_error");
    assert_eq!(
        *disconnected.operation.lock().expect("operations"),
        ["move:Junk Mail", "detail"]
    );
    assert_eq!(state(&server, "a"), ("INBOX".into(), false, None));
    assert_eq!(before, head(&server));
    let recovered = Arc::new(Fake::default());
    server
        .state
        .services
        .install_mail_source("work", recovered.clone());
    assert_eq!(spam(&server, "a", true).await.status, 200);
    assert_eq!(
        *recovered.operation.lock().expect("operations"),
        ["detail", "move:Junk Mail"]
    );
    let after = head(&server);
    assert_eq!(spam(&server, "a", true).await.status, 200);
    assert_eq!(after, head(&server));
    // OK without a locator confirms the first move, but undo waits for a
    // subsequent synchronization to locate the message under the target.
    spam(&server, "a", false)
        .await
        .assert_error(502, "upstream_error");
    assert_eq!(after, head(&server));
}

async fn settled(server: &Server, ids: &[&str]) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let settled = server
                .state
                .db
                .read(|conn| {
                    for id in ids {
                        if junk::pending(conn, id)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })
                .expect("queue state");
            if settled {
                return;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("junk worker settles");
}

#[tokio::test]
async fn queued_first_receipts_apply_rules_and_account_blocks_after_manual_overrides() {
    let fake = Arc::new(Fake::default());
    let server = Server::start(Arc::clone(&fake)).await;
    add_junk(&server);
    assert_eq!(spam(&server, "a", false).await.status, 200);
    assert_eq!(spam(&server, "c", true).await.status, 200);
    assert_eq!(
        server
            .call(
                "POST",
                "/api/senders/block",
                r#"{"accountId":"work","email":"alice@example.test"}"#
            )
            .await
            .status,
        200
    );
    server
        .state
        .db
        .transaction(|tx| {
            for id in ["a", "b", "c", "d"] {
                junk::enqueue(tx, id)?;
            }
            Ok(())
        })
        .expect("queue first receipt fixtures");
    let worker = tokio::spawn(crate::workers::junk::run(server.state.clone()));
    settled(&server, &["a", "b", "c", "d"]).await;
    assert_eq!(state(&server, "a"), ("INBOX".into(), false, Some(false)));
    assert_eq!(state(&server, "b"), ("Junk Mail".into(), true, None));
    assert_eq!(state(&server, "c"), ("Junk Mail".into(), true, Some(true)));
    assert_eq!(state(&server, "d"), ("INBOX".into(), false, None));
    assert_eq!(fake.operation.lock().expect("moves").len(), 2);

    let rule = server.call("POST", "/api/rules", r#"{"name":"Selected rule","categoryId":"cat-a","tree":{"kind":"field","field":"subject","op":"contains","value":"Invoice"}}"#).await;
    let rule_id = rule.json()["rule"]["id"].as_str().expect("id").to_owned();
    assert_eq!(
        server
            .call(
                "PUT",
                "/api/settings/junk-rules",
                &json!({"ruleIds":[rule_id]}).to_string()
            )
            .await
            .status,
        200
    );
    let other = Arc::new(Fake::default());
    server
        .state
        .services
        .install_mail_source("home", other.clone());
    server
        .state
        .db
        .transaction(|tx| {
            for id in ["a", "d"] {
                junk::enqueue(tx, id)?;
            }
            Ok(())
        })
        .expect("queue rule fixtures");
    server.state.junk_ready.notify_one();
    settled(&server, &["a", "d"]).await;
    assert_eq!(state(&server, "a"), ("INBOX".into(), false, Some(false)));
    assert_eq!(state(&server, "d"), ("Junk Mail".into(), true, None));
    assert_eq!(other.operation.lock().expect("moves").len(), 1);
    server.state.shutdown.send_replace(true);
    worker.await.expect("worker exits");
}

#[derive(Default)]
struct Incoming {
    moves: AtomicUsize,
}

impl mc_mail::types::MailSource for Incoming {
    fn provider(&self) -> mc_mail::types::MailProvider {
        mc_mail::types::MailProvider::Imap
    }

    fn verify(&self) -> mc_mail::types::MailFuture<'_, mc_mail::types::VerifyOutcome> {
        Box::pin(async { Ok(mc_mail::types::VerifyOutcome::new("fixture")) })
    }

    fn close(&self) -> mc_mail::types::MailFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn list_folders(&self) -> mc_mail::types::MailFuture<'_, Vec<mc_mail::types::FolderInfo>> {
        use mc_mail::types::{FolderInfo, FolderRole};
        Box::pin(async {
            Ok([
                ("INBOX", FolderRole::Inbox),
                ("Junk Mail", FolderRole::Junk),
            ]
            .into_iter()
            .map(|(path, role)| FolderInfo {
                id: path.to_owned(),
                name: path.to_owned(),
                role,
                unread_count: 0,
            })
            .collect())
        })
    }

    fn fetch(
        &self,
        options: mc_mail::types::FetchOptions,
    ) -> mc_mail::types::MailFuture<'_, mc_mail::types::FetchResult> {
        use mc_mail::types::{FetchResult, RawEmail, SyncCursor};
        Box::pin(async move {
            if options.folder_id.as_deref() != Some("INBOX") {
                return Ok(FetchResult::default());
            }
            Ok(FetchResult {
                emails: vec![RawEmail {
                    uid: "201".to_owned(),
                    message_id: "incoming@example.test".to_owned(),
                    thread_id: None,
                    from_name: None,
                    from_email: "alice@example.test".to_owned(),
                    to: vec!["me@example.test".to_owned()],
                    cc: Vec::new(),
                    subject: "New invoice".to_owned(),
                    sent_at: mc_shared::time::parse_instant(STAMP).expect("stamp"),
                    body_text: "Synthetic invoice".to_owned(),
                    has_attachments: false,
                    headers: Default::default(),
                }],
                cursor: Some(SyncCursor::new("7:201")),
                ..FetchResult::default()
            })
        })
    }

    fn move_message(
        &self,
        _: MessageRef,
        _: &str,
    ) -> mc_mail::types::MailFuture<'_, Option<MessageRef>> {
        Box::pin(async {
            if self.moves.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(MailError::protocol("known fixture rejection"))
            } else {
                Ok(Some(MessageRef::in_folder("301", "Junk Mail")))
            }
        })
    }
}

#[tokio::test]
async fn real_sync_queues_only_first_receipt_and_retries_known_failure_once() {
    let server = Server::start(Arc::new(Fake::default())).await;
    let incoming = Arc::new(Incoming::default());
    server
        .state
        .services
        .install_mail_source("work", incoming.clone());
    assert_eq!(
        server
            .call(
                "POST",
                "/api/senders/block",
                r#"{"accountId":"work","email":"alice@example.test"}"#
            )
            .await
            .status,
        200
    );
    assert!(crate::workers::sync::run(&server.state, incoming.as_ref(), "work", true).await);
    let id = server
        .state
        .db
        .read(|conn| {
            Ok(mail::find_by_remote_key(conn, "work", "imap:INBOX:7:201")?
                .expect("inserted")
                .id)
        })
        .expect("message id");
    let inserted = head(&server);
    let worker = tokio::spawn(crate::workers::junk::run(server.state.clone()));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let attempts = server
                .state
                .db
                .read(|conn| {
                    Ok(conn.query_row(
                        "SELECT next_attempt FROM junk_pending WHERE message_id = ?1",
                        [&id],
                        |row| row.get::<_, i64>(0),
                    )?)
                })
                .expect("next attempt");
            if attempts > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("first failed move is queued durably");
    assert_eq!(state(&server, &id), ("INBOX".into(), false, None));
    assert_eq!(head(&server), inserted);
    server
        .state
        .db
        .transaction(|tx| {
            tx.execute(
                "UPDATE junk_pending SET next_attempt = 0 WHERE message_id = ?1",
                [&id],
            )?;
            Ok(())
        })
        .expect("fixture retry clock");
    server.state.junk_ready.notify_one();
    settled(&server, &[&id]).await;
    assert_eq!(state(&server, &id), ("Junk Mail".into(), true, None));
    assert_eq!(incoming.moves.load(Ordering::SeqCst), 2);
    assert!(crate::workers::sync::run(&server.state, incoming.as_ref(), "work", true).await);
    assert!(
        !server
            .state
            .db
            .read(|conn| junk::pending(conn, &id))
            .expect("queue state")
    );
    assert_eq!(incoming.moves.load(Ordering::SeqCst), 2);
    server.state.shutdown.send_replace(true);
    worker.await.expect("worker exits");
}
