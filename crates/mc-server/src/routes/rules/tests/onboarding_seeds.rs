use std::path::PathBuf;

use mc_shared::api::UpdateOnboardingInput;
use mc_store::db::Db;
use mc_store::repos::{rules, settings};
use serde_json::{Value, json};
use uuid::Uuid;

use super::StoreServer;

struct DiskStore(PathBuf);

impl DiskStore {
    fn create() -> Self {
        let path = std::env::temp_dir().join(format!("mc-onboarding-rules-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).expect("temporary store directory");
        Self(path)
    }

    fn db(&self) -> Db {
        Db::open(self.0.join("mailcollect.sqlite")).expect("open SQLite store")
    }

    async fn start(&self) -> StoreServer {
        StoreServer::start_with_db(self.0.clone(), self.db()).await
    }
}

impl Drop for DiskStore {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!("could not clean up onboarding fixture: {error}");
        }
    }
}

async fn items(server: &StoreServer, path: &str) -> Vec<Value> {
    let (status, body) = server.call("GET", path, None).await;
    assert_eq!(status, 200, "{path}");
    body["items"].as_array().expect("items array").clone()
}

async fn save_profile(server: &StoreServer, name: &str) {
    let input = json!({"displayName": name});
    let (status, body) = server
        .call("PUT", "/api/profile", Some(&input.to_string()))
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["profile"]["displayName"], name);
}

#[tokio::test]
async fn onboarding_seeds_without_a_profile_and_defers_personal_until_profile_exists() {
    let store = DiskStore::create();
    let server = store.start().await;
    assert!(items(&server, "/api/rules").await.is_empty());
    assert_eq!(
        server.call("GET", "/api/profile", None).await,
        (200, json!({"profile": null}))
    );
    let (status, state) = server
        .call("PUT", "/api/onboarding", Some(r#"{"completed":true}"#))
        .await;
    assert_eq!(status, 200);
    assert_eq!(state, json!({"completed": true, "skipped": false}));
    let persisted = store.db().read(rules::list).expect("seed persisted on PUT");
    assert_eq!(
        persisted.len(),
        1,
        "the write must create the broadcast seed before any listing"
    );

    let list = items(&server, "/api/rules").await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "群发/通知");
    let categories = items(&server, "/api/categories").await;
    assert_eq!(categories.len(), 1);
    assert_eq!(categories[0]["id"], list[0]["categoryId"]);
    assert_eq!(categories[0]["broadcast"], true);
    assert_eq!(categories[0]["enterTodo"], false);
    assert_eq!(
        server.call("GET", "/api/profile", None).await,
        (200, json!({"profile": null}))
    );
    drop(server);

    let server = store.start().await;
    assert_eq!(
        server.call("GET", "/api/onboarding", None).await,
        (200, state)
    );
    assert_eq!(items(&server, "/api/rules").await, list);
    save_profile(&server, "甲").await;
    assert_eq!(
        items(&server, "/api/rules").await,
        list,
        "one character is not a matchable name"
    );
    save_profile(&server, "张三").await;
    let seeded = items(&server, "/api/rules").await;
    assert_eq!(seeded.len(), 2);
    assert_eq!(seeded[0]["name"], "点名给我");
    assert_eq!(seeded[0]["tree"]["value"], "张三");
    assert_eq!(seeded[1], list[0]);
    save_profile(&server, "李四").await;
    let reconciled = items(&server, "/api/rules").await;
    assert_eq!(reconciled[0]["id"], seeded[0]["id"]);
    assert_eq!(reconciled[0]["tree"]["value"], "李四");
    let personal_id = reconciled[0]["id"].as_str().expect("personal id");
    let path = format!("/api/rules/{personal_id}");
    let edited_tree =
        json!({"kind":"field", "field":"subject", "op":"contains", "value":"保留编辑"});
    let patch = json!({"tree": edited_tree, "enabled": false});
    assert_eq!(
        server
            .call("PATCH", &path, Some(&patch.to_string()))
            .await
            .0,
        200
    );
    save_profile(&server, "王五").await;
    let edited = items(&server, "/api/rules").await;
    assert_eq!(edited[0]["tree"], edited_tree);
    assert_eq!(edited[0]["enabled"], false);

    let personal_category = reconciled[0]["categoryId"]
        .as_str()
        .expect("personal category id");
    assert_eq!(
        server
            .call(
                "DELETE",
                &format!("/api/categories/{personal_category}?confirm=true"),
                None
            )
            .await
            .0,
        200
    );
    let broadcast = list[0]["id"].as_str().expect("broadcast id");
    assert_eq!(
        server
            .call("DELETE", &format!("/api/rules/{broadcast}"), None)
            .await
            .0,
        200
    );
    drop(server);
    let server = store.start().await;
    save_profile(&server, "赵六").await;
    assert_eq!(
        server
            .call("PUT", "/api/onboarding", Some(r#"{"skipped":true}"#))
            .await
            .0,
        200
    );
    assert!(
        items(&server, "/api/rules").await.is_empty(),
        "neither deleted seed is replayed"
    );
}

#[tokio::test]
async fn onboarding_seeds_on_an_explicit_skip_without_completion() {
    let store = DiskStore::create();
    let server = store.start().await;
    let expected = json!({"completed": false, "skipped": true});
    assert_eq!(
        server
            .call("PUT", "/api/onboarding", Some(r#"{"skipped":true}"#))
            .await,
        (200, expected.clone())
    );
    let saved = store
        .db()
        .read(rules::list)
        .expect("broadcast persisted on skip");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, "seed-rule-broadcast");
    drop(server);
    let server = store.start().await;
    assert_eq!(
        server.call("GET", "/api/onboarding", None).await,
        (200, expected)
    );
    assert_eq!(items(&server, "/api/rules").await[0]["id"], saved[0].id);
}

#[tokio::test]
async fn onboarding_seeds_backfills_existing_skip_without_a_profile() {
    let store = DiskStore::create();
    store
        .db()
        .transaction(|tx| {
            settings::update_onboarding(
                tx,
                &UpdateOnboardingInput {
                    completed: None,
                    skipped: Some(true),
                },
            )
        })
        .expect("legacy skipped state");
    let server = store.start().await;
    assert_eq!(
        server.call("GET", "/api/onboarding", None).await,
        (200, json!({"completed": false, "skipped": true}))
    );
    let rules = items(&server, "/api/rules").await;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["name"], "群发/通知");
}
