use std::sync::Arc;

use mc_shared::domain::MailProvider;
use serde_json::{Value, json};

use crate::app::test_support::{TEST_TOKEN, TestServer, state};

use super::AppState;

mod graph;
mod imap;

const ACCOUNT: &str = "search-fixture-account";
const F1: &str = "search-fixture-inbox";
const F2: &str = "search-fixture-other";

fn seed(state: &AppState, provider: MailProvider) {
    let wire = match provider {
        MailProvider::Imap => "imap",
        MailProvider::Pop3 => "pop3",
        MailProvider::Graph => "graph",
        MailProvider::Ews => "ews",
    };
    state.db.transaction(|tx| {
        tx.execute("INSERT INTO accounts(id,provider,label,email,config_json,created_at,updated_at)
         VALUES (?1,?2,'Fixture','reader@example.test','{}','2026','2026')", [ACCOUNT, wire])?;
        tx.execute_batch("INSERT INTO folders(id,account_id,path,name,role,created_at,updated_at)
         VALUES ('search-fixture-inbox','search-fixture-account','INBOX','Inbox','inbox','2026','2026'),
                ('search-fixture-other','search-fixture-account','Other','Other','none','2026','2026'),
                ('search-fixture-junk','search-fixture-account','Junk','Junk','junk','2026','2026');")?;
        for (id, folder, native, text, date) in [
            ("one", F1, "INBOX", "项目 Project first", "2026-11-11T00:00:00Z"),
            ("two", F2, "Other", "项目 Project second", "2026-11-12T00:00:00Z"),
            ("noise", F2, "Other", "Ordinary notice", "2026-11-12T00:00:00Z"),
        ] {
            let uid = if id == "noise" { "2" } else { "1" };
            let remote_key = match provider {
                MailProvider::Imap => format!("imap:{native}:41:{uid}"),
                MailProvider::Graph => format!("graph:{id}"),
                MailProvider::Ews | MailProvider::Pop3 => format!("{wire}:{id}"),
            };
            tx.execute("INSERT INTO messages(id,account_id,folder_id,remote_key,uid,uidvalidity,subject,
             from_email,sent_at,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,41,?6,
             'sender@example.test',?7,?7,?7)", [id,ACCOUNT,folder,&remote_key,uid,text,date])?;
        }
        Ok(())
    }).expect("seed synthetic local data");
}

fn query(extra: &str) -> String {
    format!("/api/search?source=server&accountId={ACCOUNT}&q=project{extra}")
}

async fn get(server: &TestServer, path: &str) -> (u16, Value) {
    let response = server.call("GET", path, Some(TEST_TOKEN), None).await;
    assert!(!response.body.contains("synthetic-password"));
    assert!(!response.body.contains("synthetic-token"));
    (response.status, response.json())
}

async fn page(server: &TestServer, path: &str) -> Value {
    let (status, body) = get(server, path).await;
    assert_eq!(status, 200, "{body}");
    body
}

fn ids(page: &Value) -> Vec<&str> {
    page["items"]
        .as_array()
        .expect("results")
        .iter()
        .map(|row| row["id"].as_str().expect("message ID"))
        .collect()
}

#[tokio::test]
async fn legacy_and_unsupported_search_keep_local_shape_and_scope() {
    for provider in [MailProvider::Pop3, MailProvider::Ews] {
        let state = state();
        seed(&state, provider);
        let server = TestServer::start_with_state(state).await;
        assert_eq!(server.call("GET", &query(""), None, None).await.status, 401);
        let local = page(
            &server,
            &format!("/api/search?accountId={ACCOUNT}&q=project"),
        )
        .await;
        assert!(local.get("source").is_none() && local.get("fallback").is_none());
        assert_eq!(
            local,
            page(
                &server,
                &format!("/api/search?accountId={ACCOUNT}&q=project&source=local")
            )
            .await
        );
        let first = page(&server, &query("&limit=1")).await;
        assert_eq!(
            (first["source"].as_str(), first["fallback"].as_str()),
            (Some("local"), Some("unsupported"))
        );
        assert_eq!(ids(&first), ["two"]);
        let cursor = first["nextCursor"].as_str().expect("fallback cursor");
        let next = page(&server, &query(&format!("&limit=1&cursor={cursor}"))).await;
        assert_eq!(ids(&next), ["one"]);
        assert_eq!(get(&server, &query("&folderId=foreign")).await.0, 404);
        assert_eq!(
            get(
                &server,
                "/api/search?source=server&accountId=absent&q=project"
            )
            .await
            .0,
            404
        );
        assert_eq!(
            get(&server, "/api/search?source=server&q=project").await.0,
            400
        );
        assert_eq!(
            get(
                &server,
                &format!("/api/search?source=server&accountId={ACCOUNT}&q=%20")
            )
            .await
            .0,
            400
        );
        assert_eq!(
            ids(&page(&server, "/api/search?accountId=absent&q=project").await),
            Vec::<&str>::new()
        );
    }
}
