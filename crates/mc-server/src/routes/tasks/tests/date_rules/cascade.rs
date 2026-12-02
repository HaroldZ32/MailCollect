use super::*;
use mc_store::repos::{accounts, mail, task_labels, todos};

#[tokio::test]
async fn task_and_parent_deletion_remove_labels_with_one_tombstone_each() {
    for mode in ["task", "mail", "account"] {
        let server = TestServer::start().await;
        let tasks = seed(&server.state);
        let category = category(&server, "Cleanup").await;
        rule(
            &server,
            &category,
            "Dated task",
            on("task.due_at", "2099-01-15"),
        )
        .await;
        assert_eq!(ids(&server, &category).await, [tasks[0].clone()]);
        server
            .db()
            .transaction(|tx| {
                let changed = match mode {
                    "task" => todos::delete(tx, &tasks[0])?,
                    "mail" => mail::delete(tx, "m1")?,
                    "account" => accounts::delete(tx, "a")?,
                    _ => unreachable!("fixture mode"),
                };
                assert!(changed);
                Ok(())
            })
            .expect("delete cascades");
        let results = server
            .db()
            .read(|conn| {
                assert!(task_labels::load(conn)?.is_empty());
                mc_store::change_log::entries_since(conn, 0, 1000)
            })
            .expect("append-only log");
        let removed: Vec<_> = results
            .iter()
            .filter(|record| {
                record.entity == "task_rule_labels" && record.op == mc_store::change_log::Op::Delete
            })
            .collect();
        assert_eq!(removed.len(), 1, "{mode}");
        assert_eq!(
            removed[0].entity_id,
            json!([tasks[0], category]).to_string()
        );
        let filtered = get(
            &server,
            &format!("/api/tasks/by-date-rule?categoryIds={category}"),
        )
        .await;
        assert_eq!(filtered["items"], json!([]));
    }
}
