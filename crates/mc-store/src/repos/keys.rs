//! Public key metadata and AEAD-sealed private containers.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use mc_shared::security::{KeyScheme, KeyView};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::{
    change_log::{self, Op},
    crypto::SecretKey,
    db::{Result, StoreError},
};

pub struct StoredKey {
    pub view: KeyView,
    pub public: Vec<u8>,
    sealed: Option<String>,
    pub needs_passphrase: bool,
}

impl StoredKey {
    pub fn private(&self, key: &SecretKey) -> Result<Option<Vec<u8>>> {
        self.sealed
            .as_deref()
            .map(|cipher| {
                let encoded = key.decrypt(cipher).map_err(|_| invalid())?;
                STANDARD.decode(encoded).map_err(|_| invalid())
            })
            .transpose()
    }
}

fn invalid() -> StoreError {
    StoreError::Data("invalid local key record".to_owned())
}

fn row(row: &Row<'_>) -> rusqlite::Result<(String, Vec<u8>, Option<String>, bool)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn record(
    (json, public, sealed, needs_passphrase): (String, Vec<u8>, Option<String>, bool),
) -> Result<StoredKey> {
    let mut view: KeyView = serde_json::from_str(&json).map_err(|_| invalid())?;
    if let Some(end) = view
        .expires_at
        .as_deref()
        .and_then(|value| value.parse::<jiff::Timestamp>().ok())
        && end <= jiff::Timestamp::now()
    {
        view.can_sign = false;
        view.can_encrypt = false;
    }
    view.has_private = sealed.is_some();
    Ok(StoredKey {
        view,
        public,
        sealed,
        needs_passphrase,
    })
}

pub fn list(conn: &Connection, scheme: KeyScheme) -> Result<Vec<StoredKey>> {
    let mut stmt = conn.prepare("SELECT view_json,public_material,private_ciphertext,needs_passphrase FROM message_keys WHERE scheme=?1 ORDER BY id")?;
    let rows = stmt.query_map([scheme.as_str()], row)?;
    rows.map(|item| record(item?)).collect()
}

pub fn get(conn: &Connection, scheme: KeyScheme, id: &str) -> Result<Option<StoredKey>> {
    conn.query_row("SELECT view_json,public_material,private_ciphertext,needs_passphrase FROM message_keys WHERE scheme=?1 AND id=?2",
        params![scheme.as_str(),id],row).optional()?.map(record).transpose()
}

pub fn insert(
    conn: &Connection,
    secret_key: &SecretKey,
    view: &KeyView,
    public: &[u8],
    private: Option<&[u8]>,
    needs_passphrase: bool,
) -> Result<(KeyView, bool)> {
    let prior = get(conn, view.scheme, &view.id)?;
    if let Some(prior) = &prior
        && (prior.view.has_private || private.is_none())
    {
        return Ok((prior.view.clone(), false));
    }
    let mut view = view.clone();
    view.has_private = private.is_some();
    let sealed = private
        .map(|material| {
            secret_key
                .encrypt(&STANDARD.encode(material))
                .map_err(|_| invalid())
        })
        .transpose()?;
    let json = serde_json::to_string(&view).map_err(|_| invalid())?;
    conn.execute("INSERT INTO message_keys(scheme,id,view_json,public_material,private_ciphertext,needs_passphrase) VALUES(?1,?2,?3,?4,?5,?6)
        ON CONFLICT(scheme,id) DO UPDATE SET view_json=excluded.view_json,public_material=excluded.public_material,private_ciphertext=excluded.private_ciphertext,needs_passphrase=excluded.needs_passphrase",
        params![view.scheme.as_str(),&view.id,&json,public,&sealed,needs_passphrase && view.has_private])?;
    let created = prior.is_none();
    change_log::append(
        conn,
        "message_keys",
        &view.id,
        if created { Op::Insert } else { Op::Update },
        &json,
    )?;
    Ok((view, created))
}

pub fn delete(conn: &Connection, scheme: KeyScheme, id: &str) -> Result<bool> {
    let in_use = conn.query_row("SELECT EXISTS(SELECT 1 FROM outbox WHERE status != 'sent'
        AND json_extract(message_json,'$.security.scheme')=?1
        AND (json_extract(message_json,'$.security.signKeyId')=?2 OR EXISTS(
            SELECT 1 FROM json_each(message_json,'$.security.recipientKeys') WHERE json_extract(value,'$.keyId')=?2)))",
        params![scheme.as_str(),id],|row|row.get::<_,bool>(0))?;
    if in_use {
        return Err(StoreError::Conflict(
            "key is used by an unfinished outbox item".into(),
        ));
    }
    if conn.execute(
        "DELETE FROM message_keys WHERE scheme=?1 AND id=?2",
        params![scheme.as_str(), id],
    )? == 0
    {
        return Ok(false);
    }
    change_log::append(
        conn,
        "message_keys",
        id,
        Op::Delete,
        &serde_json::json!({"scheme":scheme,"id":id}).to_string(),
    )?;
    Ok(true)
}

pub fn set_first_passphrase(
    conn: &Connection,
    master: &SecretKey,
    scheme: KeyScheme,
    id: &str,
    material: &[u8],
) -> Result<bool> {
    let sealed = master
        .encrypt(&STANDARD.encode(material))
        .map_err(|_| invalid())?;
    Ok(conn.execute("UPDATE message_keys SET private_ciphertext=?1,needs_passphrase=0 WHERE scheme=?2 AND id=?3 AND needs_passphrase=1",params![sealed,scheme.as_str(),id])?==1)
}
