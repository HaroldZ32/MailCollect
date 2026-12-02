use super::*;

#[tokio::test]
async fn deletion_rejects_same_count_replacement_and_rolls_back_failed_tombstones() {
    let server = TestServer::start().await;
    seed(&server.state);
    let target = category(&server, "Mixed references").await;
    server
        .db()
        .transaction(|tx| {
            tx.execute(
                "UPDATE messages SET subject = 'different' WHERE id = 'm2'",
                [],
            )?;
            Ok(())
        })
        .expect("one matching mail message");
    let mail = call(
        &server,
        "POST",
        "/api/rules",
        json!({
            "name":"Mail", "categoryId":target,
            "tree":{"kind":"field","field":"subject","op":"contains","value":"s"}
        }),
        201,
    )
    .await;
    let mail_id = mail["rule"]["id"].as_str().expect("mail id");
    server
        .db()
        .transaction(|tx| {
            use mc_store::repos::tags::{CategoryHit, replace_mail_categories};
            replace_mail_categories(
                tx,
                "m1",
                &[CategoryHit {
                    category_id: target.clone(),
                    rule_id: Some(mail_id.into()),
                }],
            )?;
            Ok(())
        })
        .expect("mail tag");
    let tree = on("task.due_at", "2099-01-15");
    let stale = rule(&server, &target, "First", tree.clone()).await;
    let url = format!("/api/categories/{target}/deletion");
    let prior = get(&server, &url).await;
    for count in [
        "mailRuleCount",
        "mailLabelCount",
        "taskRuleCount",
        "taskLabelCount",
    ] {
        assert_eq!(prior[count], 1);
    }
    let legacy = call(
        &server,
        "DELETE",
        &format!("/api/categories/{target}"),
        Value::Null,
        409,
    )
    .await;
    assert!(
        legacy["error"]["message"]
            .as_str()
            .expect("message")
            .contains("1 条规则、1 封邮件标签")
    );
    let old = prior["revision"].as_str().expect("revision");
    call(&server, "DELETE", &url, Value::Null, 409).await;
    call(
        &server,
        "DELETE",
        &format!("{url}?confirm=true"),
        Value::Null,
        400,
    )
    .await;
    call(
        &server,
        "DELETE",
        &format!("/api/rules/tasks/{stale}"),
        Value::Null,
        200,
    )
    .await;
    rule(&server, &target, "Replacement", tree).await;
    call(
        &server,
        "DELETE",
        &format!("{url}?confirm=true&revision={old}"),
        Value::Null,
        409,
    )
    .await;
    let current = get(&server, &url).await;
    let current = current["revision"].as_str().expect("new revision");
    assert_ne!(old, current);
    let confirmation = format!("{url}?confirm=true&revision={current}");
    server
        .db()
        .transaction(|tx| {
            tx.execute_batch(
                "CREATE TEMP TRIGGER reject_task_label_delete BEFORE INSERT ON change_log
            WHEN NEW.entity = 'task_rule_labels' AND NEW.op = 'delete'
            BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
            )?;
            Ok(())
        })
        .expect("fault injection");
    let before = change_log_len(&server.state);
    let snapshot = get(&server, &url).await;
    call(&server, "DELETE", &confirmation, Value::Null, 500).await;
    assert_eq!(before, change_log_len(&server.state));
    assert_eq!(get(&server, &url).await, snapshot);
    server
        .db()
        .transaction(|tx| {
            tx.execute_batch("DROP TRIGGER reject_task_label_delete")?;
            Ok(())
        })
        .expect("remove fault");
    call(&server, "DELETE", &confirmation, Value::Null, 200).await;
    assert!(ids(&server, &target).await.is_empty());
    assert_eq!(get(&server, "/api/rules/tasks").await["items"], json!([]));
    assert!(change_log_len(&server.state) > before);
}
