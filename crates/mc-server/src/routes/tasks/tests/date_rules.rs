use serde_json::{Value, json};

use super::{TestServer, change_log_len, seed};

async fn call(server: &TestServer, method: &str, path: &str, body: Value, status: u16) -> Value {
    let response = server.call(method, path, Some(&body.to_string())).await;
    assert_eq!(
        response.status, status,
        "{method} {path}: {}",
        response.body
    );
    response.json()
}

async fn get(server: &TestServer, path: &str) -> Value {
    let response = server.call("GET", path, None).await;
    assert_eq!(response.status, 200, "GET {path}: {}", response.body);
    response.json()
}

async fn category(server: &TestServer, name: &str) -> String {
    let response = call(
        server,
        "POST",
        "/api/categories",
        json!({
            "name": name, "enterTodo": false, "broadcast": true,
        }),
        201,
    )
    .await;
    response["category"]["id"]
        .as_str()
        .expect("category id")
        .into()
}

fn on(field: &str, date: &str) -> Value {
    json!({"kind":"field", "field": field, "op":"on", "value":date})
}

async fn rule(server: &TestServer, category: &str, name: &str, tree: Value) -> String {
    let response = call(
        server,
        "POST",
        "/api/rules/tasks",
        json!({
            "name": name, "categoryId": category, "tree": tree,
        }),
        201,
    )
    .await;
    assert_eq!(response["rule"]["tree"], tree);
    response["rule"]["id"].as_str().expect("rule id").into()
}

async fn recompute(server: &TestServer, body: Value, total: u64) {
    let response = call(server, "POST", "/api/rules/tasks/recompute", body, 202).await;
    let id = response["jobId"].as_str().expect("job id");
    let path = format!("/api/rules/tasks/recompute/{id}");
    let progress = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let progress = get(server, &path).await;
            if progress["finished"] == true {
                return progress;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("task rule job finished");
    assert_eq!(progress["total"], total);
    assert_eq!(progress["done"], total);
    assert_eq!(
        server
            .call("GET", &format!("/api/rules/recompute/{id}"), None)
            .await
            .status,
        404
    );
}

async fn ids(server: &TestServer, categories: &str) -> Vec<String> {
    let value = get(
        server,
        &format!("/api/tasks/by-date-rule?categoryIds={categories}&status=candidate"),
    )
    .await;
    assert_eq!(value["counts"]["candidate"], 3);
    value["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|row| row["id"].as_str().expect("id").into())
        .collect()
}

#[tokio::test]
async fn task_date_rules_match_new_york_days_preserve_scope_and_recompute_idempotently() {
    let server = TestServer::start().await;
    let tasks = seed(&server.state);
    call(&server, "PUT", "/api/profile", json!({
        "displayName":"Fixture", "aliases":[], "emails":["me@example.com"], "timezone":"America/New_York"
    }), 200).await;
    let target = category(&server, "DST day").await;
    let missing = category(&server, "Missing date").await;
    let on_dst = on("task.due_at", "2026-11-01");
    let first = rule(&server, &target, "New York", on_dst.clone()).await;
    let second = rule(&server, &target, "Other contributor", on_dst.clone()).await;
    rule(
        &server,
        &missing,
        "A missing date is not today",
        json!({"kind":"not", "child":on_dst}),
    )
    .await;

    let start = &tasks[0];
    let end = &tasks[1];
    for (id, date) in [
        (start, "2026-11-01T04:00:00.000Z"),
        (end, "2026-11-02T04:59:59.999Z"),
    ] {
        call(
            &server,
            "PATCH",
            &format!("/api/tasks/{id}"),
            json!({"dueAt":date}),
            200,
        )
        .await;
    }
    assert_eq!(ids(&server, &target).await, [start.clone(), end.clone()]);
    assert_eq!(ids(&server, &missing).await, [tasks[2].clone()]);
    assert_eq!(ids(&server, &format!("{target},{missing}")).await.len(), 3);
    let filtered = get(
        &server,
        &format!("/api/tasks/by-date-rule?includeBroadcast=false&categoryIds={target}"),
    )
    .await;
    assert_eq!(filtered["items"].as_array().expect("items").len(), 1);
    assert_eq!(filtered["items"][0]["ruleCategoryIds"], json!([target]));
    let old = get(&server, "/api/tasks").await;
    assert!(
        old["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item.get("ruleCategoryIds").is_none())
    );
    let mail = get(&server, "/api/rules").await;
    assert!(
        mail["items"]
            .as_array()
            .expect("mail rules")
            .iter()
            .all(|item| item["id"] != first)
    );
    call(
        &server,
        "POST",
        "/api/rules/reorder",
        json!({"ids":[first]}),
        404,
    )
    .await;

    let before = change_log_len(&server.state);
    recompute(&server, json!({"taskIds": []}), 0).await;
    recompute(&server, json!({"taskIds": [start, start]}), 1).await;
    recompute(&server, json!({}), 3).await;
    assert_eq!(before, change_log_len(&server.state));
    call(
        &server,
        "PATCH",
        &format!("/api/rules/tasks/{first}"),
        json!({"enabled":false}),
        200,
    )
    .await;
    assert_eq!(ids(&server, &target).await, [start.clone(), end.clone()]);
    call(
        &server,
        "PATCH",
        &format!("/api/tasks/{end}"),
        json!({"dueAt":"2026-11-02T05:00:00.000Z"}),
        200,
    )
    .await;
    assert_eq!(ids(&server, &target).await, std::slice::from_ref(start));
    call(
        &server,
        "DELETE",
        &format!("/api/rules/tasks/{second}"),
        Value::Null,
        200,
    )
    .await;
    assert!(ids(&server, &target).await.is_empty());
}

#[tokio::test]
async fn scoped_task_rule_validation_and_legacy_task_only_deletion() {
    let server = TestServer::start().await;
    seed(&server.state);
    let target = category(&server, "Task-only category").await;
    for tree in [
        on("date", "2026-11-01"),
        on("task.due_at", "2026-02-30"),
        json!({"kind":"field","field":"task.start_at","op":"today","which":"sent"}),
        json!({"kind":"field","field":"task.window_end","op":"exists"}),
        json!({"kind":"semantic","expr":"too broad"}),
        json!({"kind":"and","children":[]}),
    ] {
        call(
            &server,
            "POST",
            "/api/rules/tasks",
            json!({"name":"invalid","categoryId":target,"tree":tree}),
            400,
        )
        .await;
    }
    rule(
        &server,
        &target,
        "in January",
        on("task.due_at", "2099-01-15"),
    )
    .await;
    let path = format!("/api/categories/{target}/deletion");
    let preview = get(&server, &path).await;
    assert_eq!(preview["taskRuleCount"], 1);
    assert_eq!(preview["taskLabelCount"], 1);
    assert_eq!(preview["mailRuleCount"], 0);
    assert_eq!(preview["mailLabelCount"], 0);
    let key = mc_store::repos::task_labels::KEY;
    assert!(get(&server, "/api/settings").await.get(key).is_none());
    call(&server, "PUT", "/api/settings", json!({ (key): {} }), 400).await;
    call(
        &server,
        "DELETE",
        &format!("/api/categories/{target}"),
        Value::Null,
        200,
    )
    .await;
    assert!(ids(&server, &target).await.is_empty());
    assert_eq!(get(&server, "/api/rules/tasks").await["items"], json!([]));
}

mod cascade;
mod deletion;
mod scope;

#[tokio::test]
async fn task_window_labels_survive_a_new_server_and_spring_dst_end_is_exclusive() {
    use mc_store::db::Db;
    let data = std::env::temp_dir().join(format!("mc-date-rules-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&data).expect("fixture directory");
    let database = data.join("tasks.sqlite");
    let server = TestServer::with_db(Db::open(&database).expect("db")).await;
    let tasks = seed(&server.state);
    call(&server, "PUT", "/api/profile", json!({
        "displayName":"Fixture", "aliases":[], "emails":["me@example.com"], "timezone":"America/New_York"
    }), 200).await;
    let target = category(&server, "Spring window").await;
    call(
        &server,
        "PATCH",
        &format!("/api/tasks/{}", tasks[0]),
        json!({
            "windowStart":"2026-03-08T05:00:00.000Z", "windowEnd":"2026-03-09T03:59:59.999Z"
        }),
        200,
    )
    .await;
    call(
        &server,
        "PATCH",
        &format!("/api/tasks/{}", tasks[1]),
        json!({
            "windowStart":"2026-03-08T05:00:00.000Z", "windowEnd":"2026-03-09T04:00:00.000Z"
        }),
        200,
    )
    .await;
    let tree = json!({"kind":"and","children":[
        on("task.start_at", "2026-03-08"),
        on("task.window_end", "2026-03-08")
    ]});
    let id = rule(&server, &target, "23-hour local day", tree.clone()).await;
    assert_eq!(ids(&server, &target).await, [tasks[0].clone()]);
    drop(server);

    let reopened = TestServer::with_db(Db::open(&database).expect("reopen db")).await;
    assert_eq!(ids(&reopened, &target).await, [tasks[0].clone()]);
    let stored = get(&reopened, "/api/rules/tasks").await;
    assert_eq!(stored["items"][0]["tree"], tree);
    assert_eq!(stored["items"][0]["id"], id);
    let before = change_log_len(&reopened.state);
    recompute(&reopened, json!({}), 3).await;
    assert_eq!(change_log_len(&reopened.state), before);
    drop(reopened);
    std::fs::remove_dir_all(&data).expect("remove fixture db");
}
