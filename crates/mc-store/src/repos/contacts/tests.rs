use mc_shared::contacts::{CreateContact, CreateGroup, Suggestion, UpdateContact, UpdateGroup};

use super::*;
use crate::db::Db;

fn person(db: &Db, name: &str, emails: &[&str]) -> Contact {
    db.transaction(|tx| {
        create(
            tx,
            &CreateContact {
                name: name.to_owned(),
                emails: emails.iter().map(|email| (*email).to_owned()).collect(),
            },
        )
    })
    .expect("create contact")
}

#[test]
fn normalized_lookup_expands_current_group_and_logs_cascades() {
    let db = Db::open_in_memory().expect("schema");
    let alice = person(
        &db,
        "  Ａlice 林小雨  ",
        &["Alice@example.test", "alice@EXAMPLE.test"],
    );
    let other = person(
        &db,
        "林小雨同名",
        &["ALICE@example.test", "second@example.test"],
    );
    assert_eq!(alice.emails, ["Alice@example.test"]);
    let group = db
        .transaction(|tx| {
            create_group(
                tx,
                &CreateGroup {
                    name: "小雨组".into(),
                    contact_ids: vec![alice.id.clone(), other.id.clone(), alice.id.clone()],
                },
            )
        })
        .expect("group");
    assert_eq!(group.contact_ids, [alice.id.clone(), other.id.clone()]);
    let matches = db
        .read(|conn| autocomplete(conn, "ＡＬＩＣＥ", 50))
        .expect("lookup");
    assert!(matches.contains(&Suggestion::Group {
        id: group.id.clone(),
        name: group.name.clone(),
        emails: vec!["Alice@example.test".into(), "second@example.test".into()]
    }));
    assert!(
        db.read(|conn| autocomplete(conn, "小雨", 50))
            .expect("CJK")
            .len()
            >= 3
    );
    db.transaction(|tx| {
        update(
            tx,
            &alice.id,
            &UpdateContact {
                name: Some("新名称".into()),
                emails: Some(vec!["new@example.test".into()]),
            },
        )
    })
    .expect("rename");
    let before = db
        .read(|conn| change_log::entries_since(conn, 0, 100))
        .expect("changes");
    db.transaction(|tx| update_group(tx, &group.id, &UpdateGroup::default()))
        .expect("no-op");
    assert_eq!(
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("no duplicate log")
            .len(),
        before.len()
    );
    db.transaction(|tx| delete(tx, &alice.id))
        .expect("cascade delete");
    let groups = db.read(list_groups).expect("groups");
    assert_eq!(groups[0].contact_ids, std::slice::from_ref(&other.id));
    let log = db
        .read(|conn| change_log::entries_since(conn, 0, 100))
        .expect("cascade logs");
    assert_eq!(log.len(), before.len() + 2);
    assert_eq!(log[log.len() - 1].entity_id, group.id);
    db.transaction(|tx| delete_group(tx, &group.id))
        .expect("delete group");
    assert_eq!(db.read(list).expect("keep contact"), [other]);
}

#[test]
fn failed_log_rolls_back_contact_and_existing_membership() {
    let db = Db::open_in_memory().expect("schema");
    let contact = person(&db, "联系甲", &["first@example.test"]);
    let group = db
        .transaction(|tx| {
            create_group(
                tx,
                &CreateGroup {
                    name: "组".into(),
                    contact_ids: vec![contact.id.clone()],
                },
            )
        })
        .expect("group");
    db.transaction(|tx| {
        tx.execute_batch(
            "CREATE TEMP TRIGGER block_contact_log BEFORE INSERT ON change_log
            WHEN NEW.entity='contact_groups' AND NEW.op='update'
            BEGIN SELECT RAISE(ABORT,'injected group snapshot failure'); END;",
        )?;
        Ok(())
    })
    .expect("trigger");
    assert!(db.transaction(|tx| delete(tx, &contact.id)).is_err());
    assert_eq!(db.read(list).expect("contact restored"), [contact]);
    assert_eq!(db.read(list_groups).expect("group restored"), [group]);
    assert_eq!(
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("log")
            .len(),
        2
    );
}
