//! Account-scoped remote image exceptions. Mutations share the caller's transaction.

use mc_shared::api::RemoteContentDefault;
use mc_shared::remote_content::{ExceptionInput, Policy, RemoteException, Scope};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::settings;
use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

const ENTITY: &str = "remote_content";
pub const DEFAULT_KEY: &str = "remoteContentDefault";

pub fn revision(conn: &Connection) -> Result<String> {
    let seq: i64 = conn.query_row(
        "SELECT COALESCE(MAX(seq),0) FROM change_log WHERE entity = ?1
         OR (entity = 'settings' AND entity_id = ?2)
         OR (entity IN ('accounts','messages') AND op = 'delete')",
        [ENTITY, DEFAULT_KEY],
        |row| row.get(0),
    )?;
    Ok(seq.to_string())
}

pub fn read(conn: &Connection) -> Result<Policy> {
    let default = match settings::get(conn, DEFAULT_KEY)? {
        None => RemoteContentDefault::Block,
        Some(Value::String(mode)) if mode == "allow" => RemoteContentDefault::Allow,
        Some(Value::String(mode)) if mode == "block" => RemoteContentDefault::Block,
        Some(_) => return Err(StoreError::Data("invalid remote image default".to_owned())),
    };
    let mut statement = conn.prepare(
        "SELECT id,scope,account_id,key,action FROM remote_content_exceptions ORDER BY account_id,scope,key",
    )?;
    let mut rows = statement.query([])?;
    let mut exceptions = Vec::new();
    while let Some(row) = rows.next()? {
        let scope = match row.get::<_, String>(1)?.as_str() {
            "message" => Scope::Message,
            "site" => Scope::Site,
            "sender" => Scope::Sender,
            _ => return Err(StoreError::Data("invalid remote image scope".to_owned())),
        };
        let action = match row.get::<_, String>(4)?.as_str() {
            "allow" => RemoteContentDefault::Allow,
            "block" => RemoteContentDefault::Block,
            _ => return Err(StoreError::Data("invalid remote image action".to_owned())),
        };
        exceptions.push(RemoteException {
            id: row.get(0)?,
            policy: ExceptionInput {
                scope,
                action,
                account_id: row.get(2)?,
                key: row.get(3)?,
            },
        });
    }
    Ok(Policy {
        default,
        exceptions,
        revision: revision(conn)?,
    })
}

pub fn for_message(conn: &Connection, id: &str, account_id: &str) -> Result<Option<Policy>> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE id=?1 AND account_id=?2)",
        [id, account_id],
        |row| row.get(0),
    )?;
    exists.then(|| read(conn)).transpose()
}

pub fn put(conn: &Connection, input: ExceptionInput) -> Result<(RemoteException, bool)> {
    let account_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=?1)",
        [&input.account_id],
        |row| row.get(0),
    )?;
    if !account_exists {
        return Err(StoreError::NotFound("account".to_owned()));
    }
    let message_id = if input.scope == Scope::Message {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE id=?1 AND account_id=?2)",
            [&input.key, &input.account_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StoreError::NotFound("message".to_owned()));
        }
        Some(input.key.as_str())
    } else {
        None
    };
    let scope = input.scope.as_str();
    let action = match input.action {
        RemoteContentDefault::Allow => "allow",
        RemoteContentDefault::Block => "block",
    };
    let old: Option<(String,String)> = conn.query_row(
        "SELECT id,action FROM remote_content_exceptions WHERE scope=?1 AND account_id=?2 AND key=?3",
        params![scope, input.account_id, input.key], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let (id, op) = match old {
        Some((id, old_action)) if old_action == action => {
            return Ok((RemoteException { id, policy: input }, false));
        }
        Some((id, _)) => (id, Op::Update),
        None => (uuid::Uuid::new_v4().to_string(), Op::Insert),
    };
    conn.execute(
        "INSERT INTO remote_content_exceptions(id,scope,account_id,message_id,key,action) VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(scope,account_id,key) DO UPDATE SET action=excluded.action",
        params![id,scope,input.account_id,message_id,input.key,action],
    )?;
    change_log::append(
        conn,
        ENTITY,
        &id,
        op,
        &json!({"scope":scope,"action":action}).to_string(),
    )?;
    Ok((RemoteException { id, policy: input }, true))
}

pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    if conn.execute("DELETE FROM remote_content_exceptions WHERE id=?1", [id])? == 0 {
        return Ok(false);
    }
    change_log::append(conn, ENTITY, id, Op::Delete, "{}")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, migrate::MIGRATION_0001_INIT};

    #[test]
    fn m1_db_keeps_its_default_and_remote_exception_changes_survive_reopen() {
        let path = std::env::temp_dir().join(format!("mc-remote-{}.sqlite", uuid::Uuid::new_v4()));
        {
            let baseline = Connection::open(&path).expect("open baseline");
            baseline
                .execute_batch(MIGRATION_0001_INIT)
                .expect("apply M1 schema");
            baseline
                .pragma_update(None, "user_version", 1)
                .expect("mark baseline");
            baseline.execute("INSERT INTO accounts (id,provider,label,email,config_json,created_at,updated_at) VALUES ('work','imap','Work','work@example.test','{}','sample','sample')", []).expect("seed");
            settings::set(&baseline, DEFAULT_KEY, &json!("allow"))
                .expect("pre-existing preference");
        }
        let (inserted, saved) = {
            let db = Db::open(&path).expect("migrate from baseline");
            let prior = db.read(read).expect("read baseline policy");
            assert_eq!(prior.default, RemoteContentDefault::Allow);
            db.transaction(|tx| {
                let (exception, changed) = put(
                    tx,
                    ExceptionInput {
                        scope: Scope::Site,
                        account_id: "work".to_owned(),
                        key: "https://images.example.test".to_owned(),
                        action: RemoteContentDefault::Block,
                    },
                )?;
                assert!(changed);
                Ok((exception, read(tx)?))
            })
            .expect("save exception")
        };
        let changed = {
            let db = Db::open(&path).expect("reopen");
            assert_eq!(db.read(read).expect("load persisted"), saved);
            db.transaction(|tx| {
                assert!(delete(tx, &inserted.id)?);
                let changed = read(tx)?;
                assert_ne!(changed.revision, saved.revision);
                assert!(!delete(tx, &inserted.id)?);
                assert_eq!(read(tx)?, changed);
                Ok(changed)
            })
            .expect("revoke exception")
        };
        let db = Db::open(&path).expect("reopen revoked");
        assert_eq!(db.read(read).expect("load revocation"), changed);
        assert!(changed.exceptions.is_empty());
        drop(db);
        std::fs::remove_file(path).expect("remove fixture");
    }
}
