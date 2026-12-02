#[path = "mail_fixture.rs"]
mod fixture;
#[path = "global_search.rs"]
mod global_search;
#[path = "junk_m2.rs"]
mod junk_m2;

use std::sync::Arc;

use mc_mail::errors::MailError;
use mc_mail::types::MessageRef;
use mc_shared::events::ServerEvent;
use mc_store::repos::{folders, mail};
use serde_json::{Value, json};

use crate::app::test_support::{TEST_TOKEN, TestServer};
use fixture::{BYTES, Fake, LOCAL_TEXT, STAMP, Server};

#[tokio::test]
async fn list_is_registered_and_uses_the_frozen_empty_page() {
    let server = TestServer::start().await;
    let response = server
        .call("GET", "/api/messages", Some(TEST_TOKEN), None)
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({"items": [], "nextCursor": null}));
    assert_eq!(
        server.call("GET", "/api/messages", None, None).await.status,
        401
    );
    // The M1-only /api/search absence assertion runs on the accepted T66 archive.
    // The additive M2 route has its own authorization and wire-contract test.
}

fn ids(page: &Value) -> Vec<&str> {
    page["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("id"))
        .collect()
}

#[tokio::test]
async fn the_list_combines_repeated_categories_literal_search_and_keyset_paging() {
    let server = Server::start(Arc::new(Fake::default())).await;
    let filter = "/api/messages?accountId=work&unreadOnly=true&categoryIds=cat-a,missing&categoryIds=cat-b,cat-a&search=75%25_Confirmed&limit=0.5";
    let first = server
        .call("GET", &format!("{filter}&cursor=broken"), "")
        .await;
    assert_eq!(first.status, 200);
    let first = first.json();
    assert_eq!(ids(&first), ["b"]);
    assert_eq!(first["items"][0]["categoryIds"], json!(["cat-b"]));
    assert_eq!(
        first["items"][0]["snippet"],
        "Local text 季度 report 75%_confirmed"
    );
    let cursor = first["nextCursor"].as_str().expect("next cursor");
    server.state.db.transaction(|tx| {
        tx.execute("INSERT INTO messages (id, account_id, folder_id, remote_key, body_text, sent_at, created_at, updated_at)
                    VALUES ('z', 'work', 'inbox', 'imap:INBOX:7:99', ?1, ?2, ?2, ?2)", (LOCAL_TEXT, STAMP))?;
        tx.execute("INSERT INTO mail_categories (message_id, category_id, created_at) VALUES ('z', 'cat-a', ?1)", [STAMP])?;
        Ok(())
    }).expect("insert new first-page item");
    let second = server
        .call("GET", &format!("{filter}&cursor={cursor}"), "")
        .await
        .json();
    assert_eq!(ids(&second), ["a"]);
    assert!(second["nextCursor"].is_null());

    for (query, expected) in [
        ("folder=archive&accountId=work", vec!["c"]),
        ("folder=archive", vec![]),
        ("folder=localised%20archive&accountId=work", vec!["c"]),
        ("accountId=missing", vec![]),
        (
            "search=%E5%AD%A3%E5%BA%A6&limit=invalid",
            vec!["z", "d", "b", "a"],
        ),
        ("search=75X_confirmed", vec![]),
    ] {
        let response = server
            .call("GET", &format!("/api/messages?{query}"), "")
            .await;
        assert_eq!(response.status, 200, "{query}");
        assert_eq!(ids(&response.json()), expected, "{query}");
    }
}

#[tokio::test]
async fn cursor_orders_rfc3339_timestamps_by_instant_and_then_id() {
    let server = Server::start(Arc::new(Fake::default())).await;
    server
        .state
        .db
        .transaction(|tx| {
            tx.execute(
                "UPDATE messages SET sent_at = '2026-11-12T09:00:00Z' WHERE id = 'b'",
                [],
            )?;
            tx.execute(
                "UPDATE messages SET sent_at = '2026-11-12T09:00:00.100Z' WHERE id = 'a'",
                [],
            )?;
            Ok(())
        })
        .expect("mix timestamp precision");
    let first = server.call("GET", "/api/messages?limit=1", "").await.json();
    assert_eq!(ids(&first), ["a"]);
    let cursor = first["nextCursor"].as_str().expect("next cursor");
    let second = server
        .call("GET", &format!("/api/messages?cursor={cursor}"), "")
        .await
        .json();
    assert_eq!(ids(&second), ["d", "b"]);
}

#[tokio::test]
async fn detail_sanitizes_html_and_download_checks_attachment_ownership() {
    let source = Arc::new(Fake::default());
    let server = Server::start(Arc::clone(&source)).await;
    let response = server.call("GET", "/api/messages/a", "").await;
    assert_eq!(response.status, 200);
    let body = response.json();
    assert_eq!(body["message"]["uid"], "11");
    assert_eq!(body["body"]["text"], LOCAL_TEXT);
    assert_eq!(body["folder"], "INBOX");
    assert_eq!(body["isRead"], false);
    assert_eq!(body["categoryIds"], json!(["cat-a"]));
    assert_eq!(
        body["body"]["html"],
        "<p>safe</p><a rel=\"noopener noreferrer\">bad link</a>"
    );
    let attachments = server.call("GET", "/api/messages/a/attachments", "").await;
    assert_eq!(attachments.status, 200);
    let items = attachments.json();
    assert_eq!(ids(&items), ["file-a", "file-pdf"]);
    assert_eq!(items["items"], body["attachments"]);

    for (attachment, mime, name) in [
        (
            "file-a",
            "application/octet-stream",
            "attachment; filename=\"__.svg\"; filename*=UTF-8''%E6%8A%A5%E5%91%8A.svg",
        ),
        (
            "file-pdf",
            "application/pdf",
            "attachment; filename=\"receipt.pdf\"; filename*=UTF-8''receipt.pdf",
        ),
    ] {
        let path = format!("/api/messages/a/attachments/{attachment}");
        let download = server.call("GET", &path, "").await;
        assert_eq!(download.status, 200);
        assert_eq!(download.body, BYTES);
        assert_eq!(download.header("content-type"), Some(mime));
        assert_eq!(download.header("content-length"), Some("4"));
        assert_eq!(download.header("content-disposition"), Some(name));
        assert_eq!(download.header("cache-control"), Some("private, no-store"));
        assert_eq!(download.header("x-content-type-options"), Some("nosniff"));
    }
    server
        .call("GET", "/api/messages/b/attachments/file-a", "")
        .await
        .assert_error(404, "not_found");
    server
        .call("GET", "/api/messages/missing/attachments", "")
        .await
        .assert_error(404, "not_found");
    let operations = source.operation.lock().expect("operations");
    assert_eq!(
        operations
            .iter()
            .filter(|op| op.as_str() == "download:file-a")
            .count(),
        1
    );
}

#[tokio::test]
async fn remote_failures_fall_back_for_detail_but_do_not_write_action_state() {
    for (error, status, code) in [
        (MailError::auth("fixture-credential"), 401, "unauthorized"),
        (
            MailError::network("fixture-credential"),
            502,
            "upstream_error",
        ),
    ] {
        let server = Server::start(Arc::new(Fake {
            error: Some(error),
            ..Fake::default()
        }))
        .await;
        let response = server.call("GET", "/api/messages/a", "").await;
        assert_eq!(response.status, 200);
        assert_eq!(
            response.json()["body"],
            json!({"text": LOCAL_TEXT, "html": null})
        );
        assert_eq!(response.json()["attachments"], json!([]));
        let events = server.state.events.replay_since(0);
        assert_eq!(events.len(), 1);
        let ServerEvent::Error(event) = events[0].event() else {
            panic!("expected error event")
        };
        assert!(!event.message.contains("fixture-credential"));
        for (method, path, body) in [
            ("GET", "/api/messages/a/attachments", ""),
            ("GET", "/api/messages/a/attachments/file-a", ""),
            ("PATCH", "/api/messages/a", "{\"isRead\":true}"),
            ("POST", "/api/messages/a/move", "{\"folder\":\"archive\"}"),
            ("DELETE", "/api/messages/a?permanent=true", ""),
        ] {
            let response = server.call(method, path, body).await;
            response.assert_error(status, code);
            assert!(!response.json().to_string().contains("fixture-credential"));
        }
        let stored = server
            .state
            .db
            .read(|conn| mail::get(conn, "a"))
            .expect("store")
            .expect("unchanged row");
        assert!(!stored.is_read);
        assert_eq!(stored.folder_id.as_deref(), Some("inbox"));
    }
}

#[tokio::test]
async fn action_routes_preserve_local_state_and_skip_an_unresolved_remote_locator() {
    let source = Arc::new(Fake::default());
    let server = Server::start(Arc::clone(&source)).await;
    for body in ["{}", "{\"isRead\":\"true\"}", "{\"isRead\":null}"] {
        server
            .call("PATCH", "/api/messages/a", body)
            .await
            .assert_error(400, "invalid_input");
    }
    let response = server
        .call("PATCH", "/api/messages/a", "{\"isRead\":true}")
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({"ok": true, "warning": null}));
    let inbox = server
        .state
        .db
        .read(|conn| folders::get(conn, "work", "INBOX"))
        .expect("store")
        .expect("inbox");
    assert_eq!(inbox.unread, 1);
    let response = server
        .call("POST", "/api/messages/a/move", "{\"folder\":\" archive \"}")
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json()["folder"], "Localised Archive");
    assert!(response.json()["warning"].is_string());
    server
        .call("GET", "/api/messages/a/attachments", "")
        .await
        .assert_error(502, "upstream_error");
    let response = server
        .call("PATCH", "/api/messages/a", "{\"isRead\":false}")
        .await;
    assert_eq!(response.status, 200);
    assert!(response.json()["warning"].is_string());
    let response = server.call("DELETE", "/api/messages/a", "").await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json()["folder"], "Recycling");
    assert!(response.json()["warning"].is_string());
    let response = server
        .call("DELETE", "/api/messages/a?permanent=1", "")
        .await;
    assert_eq!(response.status, 200);
    assert!(response.json()["folder"].is_null());
    server
        .call("GET", "/api/messages/a", "")
        .await
        .assert_error(404, "not_found");
    assert_eq!(
        *source.operation.lock().expect("operations"),
        ["read:Some(true)", "move:Localised Archive"]
    );
}

#[tokio::test]
async fn subsequent_remote_calls_use_the_reference_returned_by_move() {
    let target = MessageRef::in_folder("99", "Localised Archive");
    let source = Arc::new(Fake {
        moved: Some(target.clone()),
        ..Fake::default()
    });
    let server = Server::start(Arc::clone(&source)).await;
    let moved = server
        .call("POST", "/api/messages/a/move", "{\"folder\":\"Archive\"}")
        .await;
    assert_eq!(moved.status, 200);
    assert_eq!(
        moved.json(),
        json!({"ok": true, "folder": "Localised Archive", "warning": null})
    );
    let detail = server.call("GET", "/api/messages/a", "").await;
    assert_eq!(detail.status, 200);
    assert_eq!(detail.json()["message"]["uid"], "99");
    let deleted = server
        .call("DELETE", "/api/messages/a?permanent=true", "")
        .await;
    assert_eq!(deleted.status, 200);
    assert_eq!(
        *source.references.lock().expect("references"),
        [MessageRef::in_folder("11", "INBOX"), target.clone(), target]
    );
    assert_eq!(
        *source.operation.lock().expect("operations"),
        ["move:Localised Archive", "detail", "delete:true"]
    );
}
