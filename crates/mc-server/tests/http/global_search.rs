use std::sync::Arc;

use serde_json::{Value, json};

use super::{Fake, Server, ids};
use crate::app::test_support::{TEST_TOKEN, TestServer};

const CJK: &str = "%E8%AE%BE%E8%AE%A1%E8%AF%84%E5%AE%A1";
const DAY: &str = "fromDate=2026-03-08&toDate=2026-03-08";

#[tokio::test]
async fn m2_search_has_its_own_auth_and_exact_empty_response() {
    let server = TestServer::start().await;
    for token in [None, Some("wrong-token")] {
        let response = server
            .call("GET", "/api/search?q=fixture", token, None)
            .await;
        assert_eq!(response.status, 401);
        assert_eq!(response.json()["error"]["code"], "unauthorized");
    }
    let response = server
        .call("GET", "/api/search?q=fixture", Some(TEST_TOKEN), None)
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.json(),
        json!({"items": [], "nextCursor": null, "facets": {"people": [], "folders": [], "dates": []}})
    );
    for method in ["GET", "PATCH"] {
        let unknown = server
            .call(method, "/api/search/unknown", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(unknown.status, 404);
        assert_eq!(unknown.json()["error"]["code"], "not_found");
    }
}

#[tokio::test]
async fn m2_search_respects_real_folder_overrides_without_changing_mail_list() {
    let server = Server::start(Arc::new(Fake::default())).await;
    fixture(&server).await;
    let first = search(&server, &format!("q={CJK}")).await;
    assert_eq!(ids(&first), ["upper", "c", "d", "a", "b"]);
    assert_eq!(
        first["facets"]["folders"]
            .as_array()
            .expect("folders")
            .len(),
        3
    );
    assert!(ids(&search(&server, "folderId=trash").await).is_empty());
    assert!(ids(&search(&server, "folderId=junk").await).is_empty());
    assert!(ids(&search(&server, "accountId=home&folderId=inbox").await).is_empty());
    assert!(ids(&search(&server, "folderId=missing").await).is_empty());
    let m1 = server
        .call(
            "GET",
            &format!("/api/messages?accountId=work&folder=trash&search={CJK}"),
            "",
        )
        .await;
    assert_eq!(m1.status, 200);
    assert_eq!(ids(&m1.json()), ["trash-hit"]);

    for folder in ["trash", "junk", "inbox"] {
        assert_eq!(
            server
                .call(
                    "PATCH",
                    &format!("/api/folders/{folder}/preferences"),
                    r#"{"searchEnabled":true}"#
                )
                .await
                .status,
            200
        );
    }
    assert_eq!(ids(&search(&server, "folderId=trash").await), ["trash-hit"]);
    assert_eq!(ids(&search(&server, "folderId=junk").await), ["junk-hit"]);
    assert_eq!(
        ids(&search(&server, "folderId=inbox").await),
        ["marked-hit", "a", "b", "decoy"]
    );
    assert_eq!(
        server
            .call(
                "PATCH",
                "/api/folders/inbox/preferences",
                r#"{"searchEnabled":false}"#
            )
            .await
            .status,
        200
    );
    assert!(ids(&search(&server, "folderId=inbox").await).is_empty());
    assert_eq!(
        ids(&search(&server, "accountId=home&folderId=other-inbox").await),
        ["d"]
    );
}

#[tokio::test]
async fn m2_search_uses_literal_terms_inclusive_local_dates_and_scoped_keysets() {
    let server = Server::start(Arc::new(Fake::default())).await;
    fixture(&server).await;
    let request = format!("q={CJK}&{DAY}&limit=1.9");
    let page = search(&server, &request).await;
    assert_eq!(ids(&page), ["c"]);
    let cursor = page["nextCursor"].as_str().expect("cursor");
    assert_eq!(
        page["facets"]["people"],
        json!([{"email":"alice@example.test","count":2},{"email":"bob@example.test","count":1}])
    );
    assert_eq!(
        page["facets"]["dates"],
        json!([{"date":"2026-03-08","count":3}])
    );
    assert_eq!(
        page["facets"]["folders"],
        json!([
            {"accountId":"home","folderId":"other-inbox","path":"INBOX","count":1},
            {"accountId":"work","folderId":"archive","path":"Localised Archive","count":1},
            {"accountId":"work","folderId":"inbox","path":"INBOX","count":1}
        ])
    );
    let second = search(&server, &format!("{request}&cursor={cursor}")).await;
    assert_eq!(ids(&second), ["d"], "equal UTC stamps compare by ID");
    assert_eq!(second["facets"], page["facets"]);
    let next = second["nextCursor"].as_str().expect("next cursor");
    server.state.db.transaction(|tx| {
        tx.execute("INSERT INTO messages (id,account_id,folder_id,remote_key,subject,from_email,sent_at,created_at,updated_at)
                    VALUES ('later','work','inbox','later','设计评审', 'alice@example.test',?1,?1,?1)", ["2026-03-09T03:59:59.999999999Z"])?;
        Ok(())
    }).expect("concurrent page head insert");
    let last = search(&server, &format!("{request}&cursor={next}")).await;
    assert_eq!(ids(&last), ["a"]);
    assert!(last["nextCursor"].is_null());
    assert_eq!(
        last["facets"]["dates"],
        json!([{"date":"2026-03-08","count":4}])
    );

    for changed in [
        format!("{request}&accountId=work"),
        format!("{request}&person=Alice%40example.test"),
        format!("{request}&folderId=inbox"),
        format!("q={CJK}&fromDate=2026-03-07&limit=1"),
        String::from("q=75%25_&limit=1"),
    ] {
        let first = search(&server, &changed).await;
        assert_eq!(
            search(&server, &format!("{changed}&cursor={cursor}")).await,
            first
        );
    }
    assert_eq!(
        search(&server, &format!("{request}&cursor=broken")).await,
        search(&server, &request).await
    );
    assert_eq!(
        ids(&search(
            &server,
            &format!("q={CJK}&{DAY}&person=ALICE%40example.test")
        )
        .await),
        ["later", "c", "a"]
    );
    assert_eq!(
        ids(&search(&server, "q=%E8%AE%BE%E8%AE%A1&folderId=other-inbox").await),
        ["d"]
    );
    assert_eq!(
        ids(&search(&server, "q=75%25_&folderId=inbox").await),
        ["a", "b"]
    );
    assert!(ids(&search(&server, "fromDate=2026-03-09&toDate=2026-03-08").await).is_empty());
    server
        .call("GET", "/api/search?fromDate=2026-02-30", "")
        .await
        .assert_error(400, "invalid_input");
}

async fn search(server: &Server, query: &str) -> Value {
    let response = server
        .call("GET", &format!("/api/search?{query}"), "")
        .await;
    assert_eq!(response.status, 200, "{query}: {}", response.json());
    response.json()
}

async fn fixture(server: &Server) {
    assert_eq!(server.call("PUT", "/api/profile", r#"{"displayName":"Fixture","aliases":[],"emails":["fixture@example.test"],"timezone":"America/New_York"}"#).await.status, 200);
    server.state.db.transaction(|tx| {
        tx.execute("INSERT INTO folders (id,account_id,path,name,role,created_at,updated_at)
                    VALUES ('junk','work','Unwanted','Unwanted','junk',?1,?1)", ["2026-03-08T05:00:00Z"])?;
        for (id, timestamp, sender) in [
            ("a", "2026-03-08T05:00:00Z", "Alice@example.test"),
            ("b", "2026-03-08T04:59:59.999999999Z", "Alice@example.test"),
            ("c", "2026-03-09T03:59:59.999999998Z", "alice@example.test"),
            ("d", "2026-03-08T00:00:00-05:00", "bob@example.test"),
        ] {
            tx.execute("UPDATE messages SET subject='设计评审 75%_ Confirmed', sent_at=?2, from_email=?3 WHERE id=?1", (id, timestamp, sender))?;
        }
        for (id, folder, stamp, flags, subject) in [
            ("upper", "archive", "2026-03-09T04:00:00Z", 0, "设计评审"),
            ("trash-hit", "trash", "2026-03-08T09:00:00Z", 0, "设计评审"),
            ("junk-hit", "junk", "2026-03-08T09:00:00Z", 0, "设计评审"),
            ("marked-hit", "inbox", "2026-03-08T09:00:00Z", 1, "设计评审"),
            ("decoy", "inbox", "2026-03-08T04:00:00Z", 0, "75XA"),
        ] {
            tx.execute("INSERT INTO messages (id, account_id, folder_id, remote_key, subject, from_email, is_junk, sent_at, created_at, updated_at)
                        VALUES (?1,'work',?2,?1,?5,'fixture@example.test',?4,?3,?3,?3)", (id, folder, stamp, flags, subject))?;
        }
        Ok(())
    }).expect("search fixture");
}
