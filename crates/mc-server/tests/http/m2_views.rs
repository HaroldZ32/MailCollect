use mc_store::{
    change_log,
    repos::{mail, threads},
};
use serde_json::{Value, json};

use crate::app::test_support::{TEST_TOKEN, TestServer, state};
use crate::state::AppState;

const STAMP: &str = "2026-11-27T00:00:00Z";

fn seed() -> AppState {
    let state = state();
    state.db.transaction(|tx| {
        tx.execute("INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
            VALUES ('a','imap','Audit','a@example.invalid','{}',?1,?1),
                   ('b','imap','Budget','b@example.invalid','{}',?1,?1)", [STAMP])?;
        tx.execute("INSERT INTO folders (id,account_id,path,name,role,unread_count,created_at,updated_at,is_favorite,threaded)
            VALUES ('a-inbox','a','INBOX','Inbox','inbox',2,?1,?1,1,1),
                   ('a-second','a','OtherInbox','Secondary','inbox',0,?1,?1,0,0),
                   ('a-sent','a','Sent','Sent','sent',0,?1,?1,0,1),
                   ('b-inbox','b','INBOX','Inbox','inbox',1,?1,?1,0,1)", [STAMP])?;
        for (id, account, folder, own, parent, references, read) in [
            ("child-c", "a", "a-inbox", "child-c@example.invalid", Some("child-b@example.invalid"), r#"["child-b@example.invalid"]"#, false),
            ("root-a", "a", "a-inbox", "root@example.invalid", None, "[]", false),
            ("child-b", "a", "a-inbox", "child-b@example.invalid", Some("root@example.invalid"), r#"["root@example.invalid"]"#, true),
            ("flat-a", "a", "a-second", "flat@example.invalid", Some("root@example.invalid"), r#"["root@example.invalid"]"#, true),
            ("root-b", "b", "b-inbox", "root@example.invalid", None, "[]", false),
            ("child-1", "b", "b-inbox", "child-b@example.invalid", Some("root@example.invalid"), r#"["root@example.invalid"]"#, true),
        ] {
            tx.execute("INSERT INTO messages (id,account_id,folder_id,remote_key,message_id,in_reply_to,references_json,subject,body_text,sent_at,created_at,updated_at,is_read,reply_to_json)
                VALUES (?1,?2,?3,?4,?5,?6,?7,'题目 %_','synthetic',?8,?8,?8,?9,'[\"reply@example.invalid\"]')",
                (id, account, folder, format!("imap:INBOX:7:{id}"), own, parent, references, STAMP, read))?;
            threads::attach_rfc(tx, &mail::get(tx, id)?.expect("inserted message"))?;
        }
        Ok(())
    }).expect("fixture");
    state
}

async fn get(server: &TestServer, path: &str) -> Value {
    let response = server.call("GET", path, Some(TEST_TOKEN), None).await;
    assert_eq!(response.status, 200, "{path}: {}", response.body);
    response.json()
}

#[tokio::test]
async fn view_modes_follow_real_membership_and_recent_opens_are_idempotent() {
    let state = seed();
    let server = TestServer::start_with_state(state.clone()).await;
    assert_eq!(
        server.call("GET", "/api/views", None, None).await.status,
        401
    );
    let all = get(&server, "/api/views").await;
    assert_eq!(all["items"].as_array().expect("all").len(), 4);
    let unified = get(&server, "/api/views?mode=unified").await;
    let inbox = &unified["items"][0];
    assert_eq!(inbox["role"], "inbox");
    assert_eq!(inbox["folders"].as_array().expect("sources").len(), 3);
    assert_eq!(inbox["unread"], 3);
    assert_eq!(
        get(&server, "/api/views?mode=unified&accountId=b").await["items"][0]["unread"],
        1
    );
    assert_eq!(
        get(&server, "/api/views?mode=unread").await["items"]
            .as_array()
            .expect("unread")
            .len(),
        2
    );
    assert_eq!(
        get(&server, "/api/views?mode=favorite").await["items"][0]["id"],
        "a-inbox"
    );
    assert_eq!(
        get(&server, "/api/views?mode=recent").await["items"],
        json!([])
    );
    for (id, delta) in [
        ("b-inbox", 1),
        ("a-inbox", 1),
        ("a-inbox", 0),
        ("b-inbox", 1),
    ] {
        let before = state.db.read(change_log::latest_seq).expect("sequence");
        let response = server
            .call(
                "PUT",
                "/api/views/recent",
                Some(TEST_TOKEN),
                Some(&json!({"folderId":id}).to_string()),
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(
            state.db.read(change_log::latest_seq).expect("sequence"),
            before + delta
        );
    }
    let recent = get(&server, "/api/views?mode=recent").await;
    assert_eq!(recent["items"].as_array().expect("recent").len(), 2);
    assert_eq!(recent["items"][0]["id"], "b-inbox");
    assert_eq!(
        get(&server, "/api/folders?accountId=a").await["items"][0]["path"],
        "INBOX"
    );
}

#[tokio::test]
async fn scoped_threads_expand_without_duplicates_and_keep_other_accounts_separate() {
    let state = seed();
    let server = TestServer::start_with_state(state).await;
    let views = get(&server, "/api/views?mode=unified").await;
    let view = views["items"][0]["id"].as_str().expect("view id");
    let path = format!("/api/views/{view}/messages");
    let rows = get(&server, &path).await;
    let rows = rows["items"].as_array().expect("rows");
    assert_eq!(rows.len(), 3);
    let a = rows
        .iter()
        .find(|row| row["kind"] == "thread" && row["accountId"] == "a")
        .expect("account a thread");
    let b = rows
        .iter()
        .find(|row| row["kind"] == "thread" && row["accountId"] == "b")
        .expect("account b thread");
    assert_eq!(a["messageCount"], 3);
    assert_eq!(a["unread"], 2);
    assert_eq!(b["messageCount"], 2);
    assert_ne!(a["id"], b["id"]);
    assert!(rows.iter().any(|row| row["message"]["id"] == "flat-a"));
    let thread = format!("/api/threads/{}", a["id"].as_str().expect("thread id"));
    let members = get(
        &server,
        &format!("{thread}?viewId={view}&search=%25_&unreadOnly=1"),
    )
    .await;
    assert_eq!(members["items"].as_array().expect("filtered").len(), 2);
    let members = get(&server, &format!("{thread}?viewId={view}")).await;
    assert_eq!(
        members["items"]
            .as_array()
            .expect("scoped")
            .iter()
            .map(|item| item["id"].as_str().expect("id"))
            .collect::<Vec<_>>(),
        ["child-b", "child-c", "root-a"]
    );
    assert_eq!(
        get(&server, &thread).await["items"]
            .as_array()
            .expect("direct")
            .len(),
        4
    );
    assert_eq!(
        get(&server, "/api/messages/root-a").await["replyTo"],
        json!(["reply@example.invalid"])
    );
    assert_eq!(
        server
            .call(
                "GET",
                &format!("{thread}?folderId=b-inbox"),
                Some(TEST_TOKEN),
                None
            )
            .await
            .status,
        404
    );
    assert_eq!(
        server
            .call(
                "PATCH",
                &thread,
                Some(TEST_TOKEN),
                Some(r#"{"ignored":true}"#)
            )
            .await
            .status,
        200
    );
    assert_eq!(
        get(&server, &path).await["items"]
            .as_array()
            .expect("visible")
            .len(),
        1
    );
    assert_eq!(
        get(&server, &format!("{path}?includeIgnored=1")).await["items"]
            .as_array()
            .expect("ignored included")
            .len(),
        3
    );
    assert_eq!(get(&server, &thread).await["thread"]["ignored"], true);
    assert_eq!(
        server
            .call(
                "PATCH",
                &thread,
                Some(TEST_TOKEN),
                Some(r#"{"ignored":false}"#)
            )
            .await
            .status,
        200
    );
    assert_eq!(
        get(&server, &format!("{path}?threaded=0")).await["items"]
            .as_array()
            .expect("flat")
            .len(),
        6
    );
    let first = get(&server, &format!("{path}?limit=1")).await;
    let cursor = first["nextCursor"].as_str().expect("cursor");
    let second = get(&server, &format!("{path}?limit=1&cursor={cursor}")).await;
    assert_ne!(first["items"], second["items"]);
    let changed = get(
        &server,
        &format!("{path}?limit=1&threaded=0&cursor={cursor}"),
    )
    .await;
    assert_eq!(
        changed,
        get(&server, &format!("{path}?limit=1&threaded=0")).await
    );
}
