use std::sync::{Arc, Mutex};

use mc_mail::errors::MailError;
use mc_mail::types::{
    DeleteOptions, FetchOptions, FetchResult, MailFuture, MailProvider, MailSource,
    MessageFlagsPatch, MessageRef, VerifyOutcome,
};
use mc_store::{change_log, repos::mail};
use serde_json::{Value, json};

use crate::app::test_support::{TEST_TOKEN, TestServer, state};
use crate::state::AppState;

const STAMP: &str = "2026-11-27T00:00:00.000Z";

#[derive(Default)]
struct Provider {
    operations: Mutex<Vec<String>>,
}

impl MailSource for Provider {
    fn provider(&self) -> MailProvider {
        MailProvider::Imap
    }

    fn verify(&self) -> MailFuture<'_, VerifyOutcome> {
        Box::pin(async { Ok(VerifyOutcome::new("synthetic provider")) })
    }

    fn fetch(&self, _: FetchOptions) -> MailFuture<'_, FetchResult> {
        Box::pin(async { Ok(FetchResult::default()) })
    }

    fn close(&self) -> MailFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn set_flags(&self, reference: MessageRef, patch: MessageFlagsPatch) -> MailFuture<'_, ()> {
        Box::pin(async move {
            self.operations
                .lock()
                .expect("operations")
                .push(format!("{}:{patch:?}", reference.id));
            if reference.id == "2" {
                return Err(MailError::protocol("synthetic tagged NO"));
            }
            Ok(())
        })
    }

    fn move_message(
        &self,
        reference: MessageRef,
        target: &str,
    ) -> MailFuture<'_, Option<MessageRef>> {
        self.operations
            .lock()
            .expect("operations")
            .push(format!("{}:move:{target}", reference.id));
        Box::pin(async move {
            if reference.id == "2" {
                return Err(MailError::protocol("synthetic tagged NO"));
            }
            Ok(None)
        })
    }

    fn delete(&self, reference: MessageRef, options: DeleteOptions) -> MailFuture<'_, ()> {
        Box::pin(async move {
            self.operations
                .lock()
                .expect("operations")
                .push(format!("{}:delete:{}", reference.id, options.permanent));
            if reference.id == "2" {
                return Err(MailError::protocol("synthetic tagged NO"));
            }
            Ok(())
        })
    }
}

fn fixture() -> (AppState, Arc<Provider>) {
    let state = state();
    let adapter = Arc::new(Provider::default());
    assert!(
        state
            .services
            .install_mail_source("a", adapter.clone())
            .is_none()
    );
    assert!(
        state
            .services
            .install_mail_source("b", adapter.clone())
            .is_none()
    );
    state.db.transaction(|tx| {
        tx.execute("INSERT INTO accounts (id,provider,label,email,config_json,created_at,updated_at)
            VALUES ('a','imap','Audit','a@example.invalid','{}',?1,?1),('b','imap','Budget','b@example.invalid','{}',?1,?1)", [STAMP])?;
        tx.execute("INSERT INTO folders (id,account_id,path,name,role,unread_count,created_at,updated_at)
            VALUES ('in-a','a','INBOX','Inbox','inbox',3,?1,?1),('archive-a','a','Archive','Archive','archive',0,?1,?1),
                   ('trash-a','a','Trash','Trash','trash',0,?1,?1),('in-b','b','INBOX','Inbox','inbox',1,?1,?1)", [STAMP])?;
        for (id, account, folder, uid, sender, subject) in [
            ("m0", "a", "in-a", "1", "Ｚulu", "Ｂeta"),
            ("m1", "a", "in-a", "2", "Ａlpha", "Ｃat"),
            ("m2", "a", "in-a", "3", "charlie", "ａｌｐｈａ"),
            ("m3", "b", "in-b", "4", "same", "Another account"),
        ] {
            tx.execute("INSERT INTO messages (id,account_id,folder_id,remote_key,uid,from_name,from_email,subject,sent_at,created_at,updated_at)
                VALUES (?1,?2,?3,?4,?5,?6,'fallback@example.invalid',?7,?8,?8,?8)", (id,account,folder,format!("imap:INBOX:7:{uid}"),uid,sender,subject,STAMP))?;
        }
        Ok(())
    }).expect("seed accounts and messages");
    (state, adapter)
}

async fn request(
    server: &TestServer,
    method: &str,
    path: &str,
    body: Option<Value>,
    expected: u16,
) -> Value {
    let body = body.map(|body| body.to_string());
    let response = server
        .call(method, path, Some(TEST_TOKEN), body.as_deref())
        .await;
    assert_eq!(
        response.status, expected,
        "{method} {path}: {}",
        response.body
    );
    response.json()
}

fn message(state: &AppState, id: &str) -> mail::StoredMessage {
    state
        .db
        .read(|conn| mail::get(conn, id))
        .expect("message")
        .expect("row")
}

#[tokio::test]
async fn flag_bulk_sql_and_provider_partial_failures_preserve_other_messages() {
    let (state, adapter) = fixture();
    let server = TestServer::start_with_state(state.clone()).await;
    assert_eq!(
        server
            .call("POST", "/api/messages/bulk", None, None)
            .await
            .status,
        401
    );
    let star = json!({"isStarred":true});
    let first = request(
        &server,
        "PATCH",
        "/api/messages/m0/flag",
        Some(star.clone()),
        200,
    )
    .await;
    assert_eq!(first, json!({"ok":true,"isStarred":true,"warning":null}));
    let head = state.db.read(change_log::latest_seq).expect("seq");
    request(
        &server,
        "PATCH",
        "/api/messages/m0/flag",
        Some(star.clone()),
        200,
    )
    .await;
    assert_eq!(state.db.read(change_log::latest_seq).expect("seq"), head);
    assert_eq!(adapter.operations.lock().expect("ops").len(), 1);
    assert_eq!(
        request(&server, "PATCH", "/api/messages/m1/flag", Some(star), 502).await["error"]["code"],
        "upstream_error"
    );
    assert!(!message(&state, "m1").is_starred);

    let bulk = "/api/messages/bulk";
    let read = request(
        &server,
        "POST",
        bulk,
        Some(json!({"viewId":"in-a","filters":{},"action":{"kind":"read","isRead":true}})),
        200,
    )
    .await;
    assert_eq!(
        read["items"][0],
        json!({"id":"m0","ok":true,"warning":null})
    );
    assert_eq!(read["items"][1]["id"], "m1");
    assert_eq!(read["items"][1]["status"], 502);
    assert_eq!(read["items"][1]["error"]["code"], "upstream_error");
    assert_eq!(read["items"][2]["ok"], true);
    assert!(message(&state, "m0").is_read && message(&state, "m2").is_read);
    assert!(!message(&state, "m1").is_read && !message(&state, "m3").is_read);
    let moved = request(
        &server,
        "POST",
        bulk,
        Some(json!({"ids":["m0","m1","m3","m0"],"action":{"kind":"move","folderId":"archive-a"}})),
        200,
    )
    .await;
    assert_eq!(moved["items"].as_array().expect("items").len(), 3);
    assert_eq!(moved["items"][0]["folder"], "Archive");
    assert_eq!(moved["items"][1]["status"], 502);
    assert_eq!(moved["items"][2]["status"], 404);
    assert_eq!(message(&state, "m1").folder_id.as_deref(), Some("in-a"));
    assert_eq!(message(&state, "m3").folder_id.as_deref(), Some("in-b"));
    let archived = request(
        &server,
        "POST",
        bulk,
        Some(json!({"ids":["m0","m3"],"action":{"kind":"archive"}})),
        200,
    )
    .await;
    assert_eq!(archived["items"][0]["warning"], Value::Null);
    assert_eq!(archived["items"][1]["status"], 409);
    let delete = json!({"ids":["m2","m1"],"action":{"kind":"delete"}});
    let deleted = request(&server, "POST", bulk, Some(delete.clone()), 200).await;
    assert_eq!(deleted["items"][0]["folder"], "Trash");
    assert_eq!(deleted["items"][1]["status"], 502);
    let repeated = request(&server, "POST", bulk, Some(delete), 200).await;
    assert_eq!(
        repeated["items"][0],
        json!({"id":"m2","ok":true,"folder":"Trash","warning":null})
    );
    assert_eq!(
        adapter
            .operations
            .lock()
            .expect("ops")
            .iter()
            .filter(|op| op.starts_with("3:delete:"))
            .count(),
        1
    );
    let removed = request(
        &server,
        "POST",
        bulk,
        Some(json!({"ids":["m2"],"action":{"kind":"delete","permanent":true}})),
        200,
    )
    .await;
    assert_eq!(removed["items"][0]["folder"], Value::Null);
    assert!(removed["items"][0].get("folder").is_some());
}

#[tokio::test]
async fn mark_all_snapshots_every_filtered_id_beyond_the_page_limit() {
    let (state, _) = fixture();
    state.db.transaction(|tx| {
        for n in 0..205 {
            tx.execute("INSERT INTO messages (id,account_id,folder_id,remote_key,subject,sent_at,created_at,updated_at)
                VALUES (?1,'a','in-a',?2,'验收目标',?3,?3,?3)", (format!("local{n:03}"), format!("local:{n}"), STAMP))?;
        }
        Ok(())
    }).expect("seed more than a full page");
    let server = TestServer::start_with_state(state.clone()).await;
    let payload = json!({"viewId":"in-a","filters":{"search":" 验收目标 ","unreadOnly":true},
        "action":{"kind":"read","isRead":true}});
    let response = request(
        &server,
        "POST",
        "/api/messages/bulk",
        Some(payload.clone()),
        200,
    )
    .await;
    let items = response["items"].as_array().expect("receipt");
    assert_eq!(items.len(), 205);
    assert_eq!(items[0]["id"], "local000");
    assert_eq!(items[204]["id"], "local204");
    assert!(items.iter().all(|item| item["ok"] == true));
    assert!(!message(&state, "m0").is_read);
    assert!(message(&state, "local204").is_read);
    let head = state.db.read(change_log::latest_seq).expect("head");
    let repeated = request(&server, "POST", "/api/messages/bulk", Some(payload), 200).await;
    assert_eq!(repeated["items"], json!([]));
    assert_eq!(state.db.read(change_log::latest_seq).expect("head"), head);
}

#[tokio::test]
async fn view_and_bulk_share_all_filters_with_live_local_contacts() {
    let (state, adapter) = fixture();
    let server = TestServer::start_with_state(state.clone()).await;
    request(
        &server,
        "POST",
        "/api/contacts",
        Some(json!({"name":"合成联系人","emails":["MATCH@EXAMPLE.INVALID"]})),
        201,
    )
    .await;
    state.db.transaction(|tx| {
        tx.execute("UPDATE messages SET from_email='match@example.invalid', from_name = 'Sender %_',
                    subject='验收 %_ 进度', body_text='正文 %_ 数据', cc_json='[\"CC@example.invalid\"]',
                    is_starred=1, has_attachments=1 WHERE id IN ('m0','m3')", [])?;
        tx.execute("INSERT INTO categories (id,name,created_at,updated_at) VALUES ('cat','验收',?1,?1)", [STAMP])?;
        tx.execute("INSERT INTO mail_categories (message_id,category_id,created_at) VALUES ('m0','cat',?1),('m3','cat',?1)", [STAMP])?;
        tx.execute("INSERT INTO tags (id,name,created_at,updated_at) VALUES ('tag','验收',?1,?1)", [STAMP])?;
        tx.execute("INSERT INTO mail_tags (message_id,tag_id,created_at) VALUES ('m0','tag',?1)", [STAMP])?;
        tx.execute("UPDATE messages SET from_email='match@example.invalid', from_name = 'Sender AB',
                    subject='验收 AB 进度', body_text='正文 AB 数据', to_json='[\"CC@example.invalid\"]',
                    is_starred=1, has_attachments=1 WHERE id='m1'", [])?;
        tx.execute("INSERT INTO mail_categories (message_id,category_id,created_at) VALUES ('m1','cat',?1)", [STAMP])?;
        Ok(())
    }).expect("seed distinct filter conditions");
    let view = "/api/views/in-a/messages";
    for query in [
        "starredOnly=1",
        "contactOnly=1",
        "taggedOnly=1",
        "hasAttachments=1",
        "to=cc%40example.invalid",
    ] {
        let response = request(&server, "GET", &format!("{view}?{query}"), None, 200).await;
        assert_eq!(
            response["items"].as_array().expect("items").len(),
            2,
            "{query}"
        );
    }
    let query = "unreadOnly=1&starredOnly=1&contactOnly=1&taggedOnly=1&hasAttachments=1&from=SENDER%20%25_&to=CC%40example.invalid&subject=%25_&body=%25_&search=%E8%BF%9B%E5%BA%A6&categoryIds=cat&categoryIds=cat";
    let result = request(&server, "GET", &format!("{view}?{query}"), None, 200).await;
    assert_eq!(result["items"].as_array().expect("one item").len(), 1);
    assert_eq!(result["items"][0]["message"]["id"], "m0");
    let seq = state.db.read(change_log::latest_seq).expect("seq");
    for filters in [
        json!({"subject":" "}),
        json!({"subject":null}),
        json!({"categoryIds":[""]}),
        json!({"starredOnly":"1"}),
        json!({"sort":"subject"}),
        Value::Null,
    ] {
        request(
            &server,
            "POST",
            "/api/messages/bulk",
            Some(json!({"viewId":"in-a","filters":filters,"action":{"kind":"read","isRead":true}})),
            400,
        )
        .await;
    }
    assert_eq!(state.db.read(change_log::latest_seq).expect("seq"), seq);
    assert!(adapter.operations.lock().expect("ops").is_empty());
    let bulk = request(&server,"POST","/api/messages/bulk",Some(json!({"viewId":"in-a","filters":{
        "unreadOnly":true,"starredOnly":true,"contactOnly":true,"taggedOnly":true,"hasAttachments":true,
        "from":"SENDER %_","to":"CC@example.invalid","subject":"%_","body":"%_","search":"进度","categoryIds":["cat","cat"]},
        "action":{"kind":"read","isRead":true}})),200).await;
    assert_eq!(bulk["items"], json!([{"id":"m0","ok":true,"warning":null}]));
    assert!(message(&state, "m0").is_read);
    assert!(!message(&state, "m1").is_read && !message(&state, "m3").is_read);
}

#[tokio::test]
async fn pinned_filters_read_back_without_terms_in_the_change_feed() {
    let (state, _) = fixture();
    let server = TestServer::start_with_state(state.clone()).await;
    let path = "/api/views/preferences";
    let change_path = "/api/sync/changes";
    let marker = "synthetic-private-filter";
    let pinned = json!({"filterPinned":true,"pinnedFilters":{"subject":marker,"contactOnly":true}});
    let updated = request(&server, "PUT", path, Some(pinned.clone()), 200).await;
    assert_eq!(updated["pinnedFilters"]["subject"], marker);
    assert_eq!(request(&server, "GET", path, None, 200).await, updated);
    let head = state.db.read(change_log::latest_seq).expect("head");
    request(&server, "PUT", path, Some(pinned), 200).await;
    assert_eq!(state.db.read(change_log::latest_seq).expect("head"), head);
    assert!(
        !request(&server, "GET", change_path, None, 200)
            .await
            .to_string()
            .contains(marker)
    );
    assert_eq!(
        request(&server, "PUT", path, Some(json!({"sort":"from"})), 200).await["pinnedFilters"]["subject"],
        marker
    );
    let cleared = request(
        &server,
        "PUT",
        path,
        Some(json!({"filterPinned":false})),
        200,
    )
    .await;
    assert!(cleared.get("pinnedFilters").is_none());
    assert_eq!(cleared["preferences"]["sort"], "from");
}

#[tokio::test]
async fn sorting_preferences_and_scoped_cursor_survive_layout_changes() {
    let (state, _) = fixture();
    let server = TestServer::start_with_state(state.clone()).await;
    let view = "/api/views/in-a/messages";
    let prefs = "/api/views/preferences";
    assert_eq!(
        request(&server, "GET", prefs, None, 200).await["preferences"],
        json!({"layout":"card","sort":"sentAt","direction":"desc","filterPinned":false})
    );
    request(
        &server,
        "PUT",
        prefs,
        Some(json!({"layout":"table","direction":"asc","sort":"subject"})),
        200,
    )
    .await;
    let head = state.db.read(change_log::latest_seq).expect("seq");
    request(&server, "PUT", prefs, Some(json!({"layout":"table"})), 200).await;
    assert_eq!(state.db.read(change_log::latest_seq).expect("seq"), head);
    assert_eq!(
        request(&server, "GET", prefs, None, 200).await["preferences"]["layout"],
        "table"
    );
    let first = request(
        &server,
        "GET",
        &format!("{view}?sort=subject&direction=asc&limit=1"),
        None,
        200,
    )
    .await;
    assert_eq!(first["items"][0]["message"]["id"], "m2");
    let cursor = first["nextCursor"].as_str().expect("cursor");
    let second = request(
        &server,
        "GET",
        &format!("{view}?sort=subject&direction=asc&limit=1&cursor={cursor}"),
        None,
        200,
    )
    .await;
    assert_eq!(second["items"][0]["message"]["id"], "m0");
    let changed = request(
        &server,
        "GET",
        &format!("{view}?sort=from&direction=asc&limit=1&cursor={cursor}"),
        None,
        200,
    )
    .await;
    assert_eq!(changed["items"][0]["message"]["id"], "m1");
    assert!(
        request(&server, "GET", "/api/messages?accountId=a", None, 200).await["items"][0]
            .get("isStarred")
            .is_none()
    );
    assert!(
        request(&server, "GET", "/api/settings", None, 200).await["settings"]
            .get("layout")
            .is_none()
    );
}
