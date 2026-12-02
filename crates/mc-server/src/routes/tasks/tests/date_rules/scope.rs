use super::*;

#[tokio::test]
async fn task_order_defaults_are_scoped_and_legacy_confirm_handles_mixed_rules() {
    let server = TestServer::start().await;
    let target = category(&server, "Mixed rule scope").await;
    let mail = call(
        &server,
        "POST",
        "/api/rules",
        json!({
            "name":"Mail high order", "categoryId":target,"order":100,
            "tree":{"kind":"field","field":"subject","op":"contains","value":"abc"}
        }),
        201,
    )
    .await;
    let task_id = rule(
        &server,
        &target,
        "First task rule",
        on("task.due_at", "2099-01-15"),
    )
    .await;
    let task_url = format!("/api/rules/tasks/{task_id}");
    assert_eq!(
        get(&server, "/api/rules/tasks").await["items"][0]["order"],
        0
    );
    let task = call(&server, "PATCH", &task_url, json!({"order":-1}), 200).await;
    assert_eq!(task["rule"]["order"], -1);
    call(
        &server,
        "PATCH",
        &task_url,
        json!({"order":2147483648_i64}),
        400,
    )
    .await;
    let mail_id = mail["rule"]["id"].as_str().expect("mail rule id");
    call(
        &server,
        "PATCH",
        &format!("/api/rules/tasks/{mail_id}"),
        json!({"enabled":false}),
        404,
    )
    .await;
    let category_url = format!("/api/categories/{target}");
    let result = call(&server, "DELETE", &category_url, Value::Null, 409).await;
    assert!(
        result["error"]["message"]
            .as_str()
            .expect("legacy counts")
            .contains("1 条规则、0 封邮件标签")
    );
    call(
        &server,
        "DELETE",
        &format!("{category_url}?confirm=1"),
        Value::Null,
        200,
    )
    .await;
    for path in ["/api/rules", "/api/rules/tasks"] {
        assert_eq!(get(&server, path).await["items"], json!([]));
    }
}

#[tokio::test]
async fn empty_category_requires_a_current_m2_confirmation() {
    let server = TestServer::start().await;
    let target = category(&server, "Empty category").await;
    let url = format!("/api/categories/{target}/deletion");
    let preview = get(&server, &url).await;
    assert_eq!(preview["mailRuleCount"], 0);
    assert_eq!(preview["taskLabelCount"], 0);
    call(&server, "DELETE", &url, Value::Null, 409).await;
    let revision = preview["revision"].as_str().expect("revision");
    call(
        &server,
        "DELETE",
        &format!("{url}?confirm=true&revision={revision}"),
        Value::Null,
        200,
    )
    .await;
    assert_eq!(server.call("GET", &url, None).await.status, 404);
}
