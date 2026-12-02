//! Accounts repository.
//!
//! Accounts are the only aggregate whose rows carry secrets. Plaintext never
//! touches this module's output: the inbound password/token and the outbound
//! SMTP/EWS password are sealed with [`SecretKey`] (AES-256-GCM, see
//! `crate::crypto`) before they reach SQLite, and the change-log payload — the
//! reserved sync seam — carries only the public account projection (`id`,
//! `provider`, `label`, `email`, `enabled`, `send`). `config` is excluded on
//! purpose: it may hold a derived local path, and it is not part of the wire
//! contract that `GET /api/accounts` exposes.
//!
//! Deletion is a cascade in the schema, and a cascade is a write: every row the
//! foreign keys remove is selected first and logged with `op=delete` inside the
//! same transaction, so the change stream can replay an account removal instead
//! of resurrecting orphaned mail on another device.
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use jiff::Timestamp;
use std::collections::BTreeMap;

use rusqlite::{Connection, Row, params};
use serde_json::Value;
use uuid::Uuid;

use mc_shared::api::{AccountSendInput, AccountView, CreateAccountInput, UpdateAccountInput};
use mc_shared::domain::{Account, AccountSendConfig, MailAuthMode, MailProvider};

use crate::change_log::{self, Op};
use crate::crypto::SecretKey;
use crate::db::{Result, StoreError};

/// Change-log entity name for account rows.
const ENTITY: &str = "accounts";

const COLUMNS: &str = "id, provider, label, email, config_json, secret_cipher,
                       smtp_secret_cipher, enabled, last_sync_at, created_at";

/// One account row, including the write-only secret ciphertexts (never exposed).
#[derive(Debug, Clone)]
struct AccountRow {
    id: String,
    provider: MailProvider,
    label: String,
    email: String,
    config: BTreeMap<String, String>,
    secret_cipher: Option<String>,
    smtp_secret_cipher: Option<String>,
    enabled: bool,
    last_sync_at: Option<String>,
    created_at: String,
}

impl AccountRow {
    /// The shared account projection; `config` stays a non-secret string map.
    fn to_account(&self) -> Account {
        Account {
            id: self.id.clone(),
            provider: self.provider,
            label: self.label.clone(),
            email: self.email.clone(),
            config: self.config.clone(),
            enabled: self.enabled,
            created_at: self.created_at.clone(),
            send: parse_send_config(&self.config),
        }
    }

    fn to_record(&self) -> AccountRecord {
        AccountRecord {
            account: self.to_account(),
            has_secret: has_ciphertext(self.secret_cipher.as_deref()),
            has_smtp_secret: has_ciphertext(self.smtp_secret_cipher.as_deref()),
            last_sync_at: self.last_sync_at.clone(),
        }
    }
}

/// Store projection of one account: the shared [`Account`] plus the
/// secret-presence facts the API needs. It never contains a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    /// The non-secret account itself.
    pub account: Account,
    /// Whether an inbound password/token is stored.
    pub has_secret: bool,
    /// Whether an SMTP/EWS password is stored.
    pub has_smtp_secret: bool,
    /// ISO 8601 stamp of the last successful sync.
    pub last_sync_at: Option<String>,
}

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

fn provider_from_db(value: &str) -> Result<MailProvider> {
    match value {
        "imap" => Ok(MailProvider::Imap),
        "pop3" => Ok(MailProvider::Pop3),
        "graph" => Ok(MailProvider::Graph),
        "ews" => Ok(MailProvider::Ews),
        other => Err(StoreError::Data(format!(
            "unknown account provider stored: {other}"
        ))),
    }
}

fn provider_wire(provider: MailProvider) -> &'static str {
    match provider {
        MailProvider::Imap => "imap",
        MailProvider::Pop3 => "pop3",
        MailProvider::Graph => "graph",
        MailProvider::Ews => "ews",
    }
}

fn auth_mode_from_db(value: Option<&str>) -> MailAuthMode {
    match value {
        Some("ntlm") => MailAuthMode::Ntlm,
        Some("oauth2") => MailAuthMode::Oauth2,
        Some("device-code") => MailAuthMode::DeviceCode,
        _ => MailAuthMode::Password,
    }
}

fn auth_mode_wire(mode: MailAuthMode) -> &'static str {
    match mode {
        MailAuthMode::Password => "password",
        MailAuthMode::Ntlm => "ntlm",
        MailAuthMode::Oauth2 => "oauth2",
        MailAuthMode::DeviceCode => "device-code",
    }
}

/// Parses the non-secret config column; non-string entries are dropped.
fn parse_string_map(json: &str) -> BTreeMap<String, String> {
    let Ok(Value::Object(map)) = serde_json::from_str(json) else {
        return BTreeMap::new();
    };
    map.into_iter()
        .filter_map(|(key, value)| value.as_str().map(|text| (key, text.to_owned())))
        .collect()
}

/// Serializes a string→string map (a map of strings always serializes).
fn serialize_config(config: &BTreeMap<String, String>) -> String {
    serde_json::json!(config).to_string()
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Parses the stored outbound settings; `None` when neither SMTP nor EWS is
/// configured, so a receive-only account never reports a half-filled object.
fn parse_send_config(config: &BTreeMap<String, String>) -> Option<AccountSendConfig> {
    let smtp_host = non_empty(config.get("smtpHost").map(String::as_str));
    let ews_url = non_empty(config.get("ewsUrl").map(String::as_str));
    if smtp_host.is_none() && ews_url.is_none() {
        return None;
    }
    let smtp_port = config
        .get("smtpPort")
        .and_then(|port| port.trim().parse::<u16>().ok())
        .filter(|port| *port > 0);
    let smtp_secure = matches!(
        config.get("smtpSecure").map(String::as_str),
        Some("1" | "true")
    );
    Some(AccountSendConfig {
        smtp_host,
        smtp_port,
        smtp_secure,
        smtp_user: non_empty(config.get("smtpUser").map(String::as_str)),
        ews_url,
        auth_mode: auth_mode_from_db(config.get("authMode").map(String::as_str)),
        signature: signature(config),
        display_name: display_name(config),
    })
}

fn signature(config: &BTreeMap<String, String>) -> Option<String> {
    config
        .get("signature")
        .filter(|signature| !signature.is_empty())
        .cloned()
}

fn display_name(config: &BTreeMap<String, String>) -> Option<String> {
    non_empty(config.get("displayName").map(String::as_str))
}

/// Writes one outbound field: absent keeps the stored value, an empty string
/// clears it, any other value replaces it.
fn set_field(config: &mut BTreeMap<String, String>, key: &str, value: Option<&str>) {
    match value {
        Some("") => {
            config.remove(key);
        }
        Some(text) => {
            config.insert(key.to_owned(), text.to_owned());
        }
        None => {}
    }
}

/// Folds the write-only outbound input into the non-secret config map.
fn apply_send_input(config: &mut BTreeMap<String, String>, send: &AccountSendInput) {
    set_field(config, "smtpHost", send.smtp_host.as_deref());
    let port = send.smtp_port.map(|port| port.to_string());
    set_field(config, "smtpPort", port.as_deref());
    set_field(
        config,
        "smtpSecure",
        send.smtp_secure
            .map(|secure| if secure { "1" } else { "0" }),
    );
    set_field(config, "smtpUser", send.smtp_user.as_deref());
    set_field(config, "ewsUrl", send.ews_url.as_deref());
    set_field(config, "authMode", send.auth_mode.map(auth_mode_wire));
    set_field(
        config,
        "signature",
        send.signature.as_ref().map(|v| v.as_deref().unwrap_or("")),
    );
    set_field(
        config,
        mc_shared::compose::SIGNATURE_HTML_KEY,
        send.signature_html
            .as_ref()
            .map(|value| value.as_deref().unwrap_or("")),
    );
    set_field(
        config,
        "displayName",
        send.display_name
            .as_ref()
            .map(|v| v.as_deref().unwrap_or("")),
    );
}

fn has_ciphertext(cipher: Option<&str>) -> bool {
    cipher.is_some_and(|cipher| !cipher.is_empty())
}

/// Seals a plaintext; an empty plaintext stores no ciphertext at all.
fn seal(key: &SecretKey, plaintext: &str) -> Result<Option<String>> {
    if plaintext.is_empty() {
        return Ok(None);
    }
    key.encrypt(plaintext)
        .map(Some)
        .map_err(|error| StoreError::Data(format!("cannot encrypt the account secret: {error}")))
}

/// Opens one stored ciphertext; [`CryptoError`](crate::crypto::CryptoError)
/// messages never carry secret material.
fn reveal(key: &SecretKey, cipher: &str) -> Result<String> {
    key.decrypt(cipher).map_err(|error| {
        StoreError::Data(format!("cannot decrypt the stored account secret: {error}"))
    })
}

fn from_row(row: &Row<'_>) -> Result<AccountRow> {
    Ok(AccountRow {
        id: row.get("id")?,
        provider: provider_from_db(&row.get::<_, String>("provider")?)?,
        label: row.get("label")?,
        email: row.get("email")?,
        config: parse_string_map(&row.get::<_, String>("config_json")?),
        secret_cipher: row.get("secret_cipher")?,
        smtp_secret_cipher: row.get("smtp_secret_cipher")?,
        enabled: row.get::<_, i64>("enabled")? == 1,
        last_sync_at: row.get("last_sync_at")?,
        created_at: row.get("created_at")?,
    })
}

/// The change-log payload: public fields only, never `config` and never a
/// ciphertext.
fn public_payload(account: &Account) -> String {
    serde_json::json!({
        "id": &account.id,
        "provider": provider_wire(account.provider),
        "label": &account.label,
        "email": &account.email,
        "enabled": account.enabled,
        "send": &account.send,
    })
    .to_string()
}

fn query_one(conn: &Connection, id: &str) -> Result<Option<AccountRow>> {
    let sql = format!("SELECT {COLUMNS} FROM accounts WHERE id = ?1");
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

fn query_all(conn: &Connection) -> Result<Vec<AccountRow>> {
    let sql = format!("SELECT {COLUMNS} FROM accounts ORDER BY created_at ASC, rowid ASC");
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut accounts = Vec::new();
    while let Some(row) = rows.next()? {
        accounts.push(from_row(row)?);
    }
    Ok(accounts)
}

/// Maps a constraint violation on insert to a typed conflict; the message never
/// echoes a value.
fn insert_error(error: rusqlite::Error) -> StoreError {
    match &error {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            StoreError::Conflict(
                "an account with this provider and address already exists".to_owned(),
            )
        }
        _ => StoreError::Sqlite(error),
    }
}

/// The API-facing projection of a record (`AccountView`).
#[must_use]
pub fn view(record: &AccountRecord) -> AccountView {
    let account = &record.account;
    AccountView {
        id: account.id.clone(),
        provider: account.provider,
        label: account.label.clone(),
        email: account.email.clone(),
        enabled: account.enabled,
        has_secret: record.has_secret,
        last_sync_at: record.last_sync_at.clone(),
        created_at: account.created_at.clone(),
        send: account.send.clone(),
        has_smtp_password: Some(record.has_smtp_secret),
        signature: signature(&account.config),
        signature_html: account
            .config
            .get(mc_shared::compose::SIGNATURE_HTML_KEY)
            .cloned()
            .filter(|value| !value.is_empty()),
        display_name: display_name(&account.config),
        sync_state: None,
        retry_at: None,
    }
}

/// Lists every account in creation order (`GET /api/accounts`).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read, and
/// [`StoreError::Data`] for a stored provider outside the schema's CHECK.
pub fn list(conn: &Connection) -> Result<Vec<AccountRecord>> {
    Ok(query_all(conn)?.iter().map(AccountRow::to_record).collect())
}

/// Number of configured accounts (`GET /api/health` reports it as
/// `accountCount`).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the table cannot be read.
pub fn count(conn: &Connection) -> Result<u32> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))?;
    u32::try_from(count)
        .map_err(|_| StoreError::Data("account count does not fit in u32".to_owned()))
}

/// Reads one account; `None` when the id is unknown.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn get(conn: &Connection, id: &str) -> Result<Option<AccountRecord>> {
    Ok(query_one(conn, id)?.as_ref().map(AccountRow::to_record))
}

/// Reads an account plus its DECRYPTED inbound secret. Only the sync engine and
/// the connection verifier may call this.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read and
/// [`StoreError::Data`] when the stored ciphertext cannot be opened.
pub fn get_with_secret(
    conn: &Connection,
    key: &SecretKey,
    id: &str,
) -> Result<Option<(Account, String)>> {
    let Some(row) = query_one(conn, id)? else {
        return Ok(None);
    };
    let secret = match row.secret_cipher.as_deref() {
        None => String::new(),
        Some(cipher) => reveal(key, cipher)?,
    };
    Ok(Some((row.to_account(), secret)))
}

/// Reads an account plus its DECRYPTED SMTP/EWS password. Only the send worker
/// may call this.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read and
/// [`StoreError::Data`] when the stored ciphertext cannot be opened.
pub fn get_with_smtp_secret(
    conn: &Connection,
    key: &SecretKey,
    id: &str,
) -> Result<Option<(Account, String)>> {
    let Some(row) = query_one(conn, id)? else {
        return Ok(None);
    };
    let password = match row.smtp_secret_cipher.as_deref() {
        None => String::new(),
        Some(cipher) => reveal(key, cipher)?,
    };
    Ok(Some((row.to_account(), password)))
}

/// Creates an account: seals both secrets, folds outbound settings into the
/// non-secret config map and appends the insert change row.
///
/// An empty `secret` stores no ciphertext (a Graph device-code account has
/// nothing to paste yet). A blank `label` falls back to the email address.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank email or an unopenable secret,
/// [`StoreError::Conflict`] when `(provider, email)` already exists, and
/// [`StoreError::Sqlite`] when the insert fails.
pub fn create(
    conn: &Connection,
    key: &SecretKey,
    input: &CreateAccountInput,
) -> Result<AccountRecord> {
    let email = input.email.trim();
    if email.is_empty() {
        return Err(StoreError::Data(
            "account email must not be empty".to_owned(),
        ));
    }
    let label = input.label.trim();
    let label = if label.is_empty() { email } else { label };

    let mut config = input.config.clone();
    if let Some(send) = &input.send {
        apply_send_input(&mut config, send);
    }
    let secret_cipher = seal(key, &input.secret)?;
    let smtp_cipher = match input
        .send
        .as_ref()
        .and_then(|send| send.smtp_password.as_deref())
    {
        None => None,
        Some(password) => seal(key, password)?,
    };

    let id = Uuid::new_v4().to_string();
    let now = now_iso();
    conn.execute(
        "INSERT INTO accounts
                (id, user_id, provider, label, email, config_json, secret_cipher,
                 smtp_secret_cipher, enabled, created_at, updated_at)
         VALUES (?1, 'local', ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?8)",
        params![
            &id,
            provider_wire(input.provider),
            label,
            email,
            serialize_config(&config),
            secret_cipher,
            smtp_cipher,
            &now
        ],
    )
    .map_err(insert_error)?;

    let record = query_one(conn, &id)?
        .ok_or_else(|| StoreError::Data("the created account could not be read back".to_owned()))?
        .to_record();
    change_log::append(
        conn,
        ENTITY,
        &record.account.id,
        Op::Insert,
        &public_payload(&record.account),
    )?;
    Ok(record)
}

/// Applies `PATCH /api/accounts/:id`: absent fields keep their value, `config`
/// replaces the map wholesale, `send` merges into it, and a present `secret`
/// rotates the inbound ciphertext (an empty string clears it).
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown id, [`StoreError::Data`] for
/// a blank label or an unopenable secret, and [`StoreError::Sqlite`] when the
/// update fails.
pub fn update(
    conn: &Connection,
    key: &SecretKey,
    id: &str,
    patch: &UpdateAccountInput,
) -> Result<AccountRecord> {
    let row = query_one(conn, id)?.ok_or_else(|| StoreError::NotFound(format!("account {id}")))?;

    let label = match &patch.label {
        Some(label) => {
            let trimmed = label.trim();
            if trimmed.is_empty() {
                return Err(StoreError::Data(
                    "account label must not be empty".to_owned(),
                ));
            }
            trimmed.to_owned()
        }
        None => row.label.clone(),
    };
    let enabled = patch.enabled.unwrap_or(row.enabled);
    let mut config = match &patch.config {
        Some(config) => config.clone(),
        None => row.config.clone(),
    };
    if let Some(send) = &patch.send {
        apply_send_input(&mut config, send);
    }
    let secret_cipher = match &patch.secret {
        None => row.secret_cipher.clone(),
        Some(secret) => seal(key, secret)?,
    };
    let smtp_cipher = match patch
        .send
        .as_ref()
        .and_then(|send| send.smtp_password.as_deref())
    {
        None => row.smtp_secret_cipher.clone(),
        Some(password) => seal(key, password)?,
    };
    let enabled_bit: i64 = if enabled { 1 } else { 0 };
    let now = now_iso();
    conn.execute(
        "UPDATE accounts
            SET label = ?1, enabled = ?2, config_json = ?3, secret_cipher = ?4,
                smtp_secret_cipher = ?5, updated_at = ?6
          WHERE id = ?7",
        params![
            label,
            enabled_bit,
            serialize_config(&config),
            secret_cipher,
            smtp_cipher,
            &now,
            &row.id
        ],
    )?;

    let record = query_one(conn, &row.id)?
        .ok_or_else(|| StoreError::Data("the updated account could not be read back".to_owned()))?
        .to_record();
    change_log::append(
        conn,
        ENTITY,
        &record.account.id,
        Op::Update,
        &public_payload(&record.account),
    )?;
    Ok(record)
}

/// Appends one delete row per id produced by `sql` (whose single `?1` is the
/// account id).
fn log_ids(conn: &Connection, entity: &str, sql: &str, account_id: &str) -> Result<()> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([account_id])?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        ids.push(row.get::<_, String>(0)?);
    }
    for id in ids {
        change_log::append(
            conn,
            entity,
            &id,
            Op::Delete,
            &serde_json::json!({"id": &id, "accountId": account_id}).to_string(),
        )?;
    }
    Ok(())
}

/// Appends one delete row per `(a, b)` pair produced by `sql`, using `a:b` as
/// the entity id (composite primary keys).
fn log_pairs(conn: &Connection, entity: &str, sql: &str, account_id: &str) -> Result<()> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([account_id])?;
    let mut pairs = Vec::new();
    while let Some(row) = rows.next()? {
        pairs.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
    }
    for (first, second) in pairs {
        let id = format!("{first}:{second}");
        change_log::append(
            conn,
            entity,
            &id,
            Op::Delete,
            &serde_json::json!({"id": &id, "accountId": account_id}).to_string(),
        )?;
    }
    Ok(())
}

/// Logs every row the foreign keys are about to cascade away.
fn log_cascade(conn: &Connection, account_id: &str) -> Result<()> {
    log_ids(
        conn,
        "attachments",
        "SELECT a.id FROM attachments a
           JOIN messages m ON m.id = a.message_id
          WHERE m.account_id = ?1",
        account_id,
    )?;
    log_pairs(
        conn,
        "mail_tags",
        "SELECT message_id, tag_id FROM mail_tags
          WHERE message_id IN (SELECT id FROM messages WHERE account_id = ?1)",
        account_id,
    )?;
    log_pairs(
        conn,
        "mail_categories",
        "SELECT message_id, category_id FROM mail_categories
          WHERE message_id IN (SELECT id FROM messages WHERE account_id = ?1)",
        account_id,
    )?;
    log_ids(
        conn,
        "todos",
        "SELECT id FROM todos
          WHERE source_message_id IN (SELECT id FROM messages WHERE account_id = ?1)",
        account_id,
    )?;
    log_ids(
        conn,
        "messages",
        "SELECT id FROM messages WHERE account_id = ?1",
        account_id,
    )?;
    log_ids(
        conn,
        "threads",
        "SELECT id FROM threads WHERE account_id = ?1",
        account_id,
    )?;
    log_ids(
        conn,
        "folders",
        "SELECT id FROM folders WHERE account_id = ?1",
        account_id,
    )?;
    log_ids(
        conn,
        "drafts",
        "SELECT id FROM drafts WHERE account_id = ?1",
        account_id,
    )?;
    log_ids(
        conn,
        "outbox",
        "SELECT id FROM outbox WHERE account_id = ?1",
        account_id,
    )?;
    log_pairs(
        conn,
        "sync_cursors",
        "SELECT account_id, resource FROM sync_cursors WHERE account_id = ?1",
        account_id,
    )?;
    Ok(())
}

/// Deletes an account and every row its foreign keys cascade into; each removed
/// row is appended to the change log in the same transaction.
///
/// Returns `false` when the id is unknown (the API maps that to 404).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when a read or write fails.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    if query_one(conn, id)?.is_none() {
        return Ok(false);
    }
    log_cascade(conn, id)?;
    conn.execute("DELETE FROM accounts WHERE id = ?1", [id])?;
    super::task_labels::prune_deleted_tasks(conn)?;
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Delete,
        &serde_json::json!({"id": id}).to_string(),
    )?;
    Ok(true)
}

/// Stamps an account's last successful sync time.
///
/// The stamp is a write, so it appends its own `update` change-log row
/// (`{"id", "lastSyncAt"}`): the sync seam must see every write (AC-M1-21), and
/// a device replaying the stream learns when the account last synced.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown id and
/// [`StoreError::Sqlite`] when the update fails.
pub fn set_last_sync(conn: &Connection, id: &str, at: &str) -> Result<()> {
    let changed = conn.execute(
        "UPDATE accounts SET last_sync_at = ?1, updated_at = ?1 WHERE id = ?2",
        params![at, id],
    )?;
    if changed == 0 {
        return Err(StoreError::NotFound(format!("account {id}")));
    }
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Update,
        &serde_json::json!({"id": id, "lastSyncAt": at}).to_string(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn key() -> SecretKey {
        SecretKey::generate().expect("test master key")
    }

    fn input(email: &str) -> CreateAccountInput {
        CreateAccountInput {
            provider: MailProvider::Imap,
            label: "工作".to_owned(),
            email: email.to_owned(),
            config: BTreeMap::from([("host".to_owned(), "imap.example.com".to_owned())]),
            secret: "hunter2".to_owned(),
            send: None,
        }
    }

    fn send_input() -> AccountSendInput {
        AccountSendInput {
            smtp_host: Some("smtp.example.com".to_owned()),
            smtp_port: Some(465),
            smtp_secure: Some(true),
            smtp_user: Some("me@example.com".to_owned()),
            smtp_password: Some("s3cret".to_owned()),
            ews_url: None,
            auth_mode: Some(MailAuthMode::Password),
            signature: Some(Some("-- \n张三".to_owned())),
            signature_html: None,
            display_name: Some(Some("张三".to_owned())),
        }
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("change log")
    }

    #[test]
    fn create_seals_the_secret_and_logs_no_secret_and_no_config() {
        let db = store();
        let master = key();
        let record = db
            .transaction(|tx| create(tx, &master, &input("me@example.com")))
            .expect("create");

        assert_eq!(record.account.label, "工作");
        assert!(record.has_secret);
        assert!(!record.has_smtp_secret);
        assert_eq!(record.last_sync_at, None);
        assert_eq!(record.account.config["host"], "imap.example.com");
        assert!(record.account.send.is_none());

        let cipher: String = db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT secret_cipher FROM accounts WHERE id = ?1",
                    [&record.account.id],
                    |row| row.get(0),
                )?)
            })
            .expect("cipher");
        assert!(cipher.starts_with("v1:"), "sealed envelope: {cipher}");
        assert!(!cipher.contains("hunter2"));

        let (_, secret) = db
            .read(|conn| get_with_secret(conn, &master, &record.account.id))
            .expect("read secret")
            .expect("account");
        assert_eq!(secret, "hunter2");

        let entries = log(&db);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entity, "accounts");
        assert_eq!(entries[0].op, Op::Insert);
        assert!(!entries[0].payload.contains("hunter2"));
        assert!(
            !entries[0].payload.contains("imap.example.com"),
            "config is excluded from the sync payload"
        );
        assert!(entries[0].payload.contains("\"provider\":\"imap\""));
    }

    #[test]
    fn create_folds_outbound_settings_and_seals_the_smtp_password() {
        let db = store();
        let master = key();
        let mut account = input("me@example.com");
        account.send = Some(send_input());

        let record = db
            .transaction(|tx| create(tx, &master, &account))
            .expect("create");
        let send = record.account.send.clone().expect("send config");
        assert_eq!(send.smtp_host.as_deref(), Some("smtp.example.com"));
        assert_eq!(send.smtp_port, Some(465));
        assert!(send.smtp_secure);
        assert_eq!(send.auth_mode, MailAuthMode::Password);
        assert_eq!(send.signature.as_deref(), Some("-- \n张三"));
        assert_eq!(send.display_name.as_deref(), Some("张三"));
        assert!(record.has_smtp_secret);
        assert_eq!(record.account.config["smtpPort"], "465");
        assert_eq!(record.account.config["smtpSecure"], "1");

        let (_, password) = db
            .read(|conn| get_with_smtp_secret(conn, &master, &record.account.id))
            .expect("read smtp secret")
            .expect("account");
        assert_eq!(password, "s3cret");
        assert!(
            !db.read(|conn| {
                Ok(conn.query_row::<String, _, _>(
                    "SELECT smtp_secret_cipher FROM accounts WHERE id = ?1",
                    [&record.account.id],
                    |row| row.get(0),
                )?)
            })
            .expect("cipher")
            .contains("s3cret")
        );

        let view = view(&record);
        assert_eq!(view.has_smtp_password, Some(true));
        assert_eq!(view.signature.as_deref(), Some("-- \n张三"));
        assert_eq!(view.send, Some(send));
    }

    #[test]
    fn an_empty_secret_is_stored_as_no_secret() {
        let db = store();
        let master = key();
        let mut account = input("graph@example.com");
        account.provider = MailProvider::Graph;
        account.secret = String::new();

        let record = db
            .transaction(|tx| create(tx, &master, &account))
            .expect("create");
        assert!(!record.has_secret);
        let cipher: Option<String> = db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT secret_cipher FROM accounts WHERE id = ?1",
                    [&record.account.id],
                    |row| row.get(0),
                )?)
            })
            .expect("cipher");
        assert_eq!(
            cipher, None,
            "NULL instead of an undecryptable empty cipher"
        );
        let (_, secret) = db
            .read(|conn| get_with_secret(conn, &master, &record.account.id))
            .expect("read")
            .expect("account");
        assert_eq!(secret, "");
    }

    #[test]
    fn a_duplicate_provider_and_email_is_a_conflict() {
        let db = store();
        let master = key();
        db.transaction(|tx| create(tx, &master, &input("me@example.com")))
            .expect("first");

        let error = db
            .transaction(|tx| create(tx, &master, &input("me@example.com")))
            .expect_err("duplicate");
        assert!(
            matches!(error, StoreError::Conflict(_)),
            "unexpected: {error}"
        );
        assert_eq!(db.read(count).expect("count"), 1);
        assert_eq!(log(&db).len(), 1, "the failed insert wrote nothing");
    }

    #[test]
    fn update_merges_fields_and_rotates_secrets() {
        let db = store();
        let master = key();
        let created = db
            .transaction(|tx| create(tx, &master, &input("me@example.com")))
            .expect("create");

        let updated = db
            .transaction(|tx| {
                update(
                    tx,
                    &master,
                    &created.account.id,
                    &UpdateAccountInput {
                        label: Some("  个人  ".to_owned()),
                        enabled: Some(false),
                        config: None,
                        send: Some(send_input()),
                        secret: Some("rotated".to_owned()),
                    },
                )
            })
            .expect("update");
        assert_eq!(updated.account.label, "个人");
        assert!(!updated.account.enabled);
        assert!(updated.account.send.is_some());
        assert!(updated.has_smtp_secret);
        let (_, secret) = db
            .read(|conn| get_with_secret(conn, &master, &created.account.id))
            .expect("read")
            .expect("account");
        assert_eq!(secret, "rotated", "a present secret rotates the ciphertext");

        let cleared = db
            .transaction(|tx| {
                update(
                    tx,
                    &master,
                    &created.account.id,
                    &UpdateAccountInput {
                        secret: Some(String::new()),
                        ..UpdateAccountInput::default()
                    },
                )
            })
            .expect("clear secret");
        assert!(!cleared.has_secret, "an empty secret clears the ciphertext");
        assert!(cleared.has_smtp_secret, "the smtp secret is left alone");
        assert_eq!(log(&db).len(), 3);
    }

    #[test]
    fn an_empty_update_keeps_every_field() {
        let db = store();
        let master = key();
        let created = db
            .transaction(|tx| create(tx, &master, &input("me@example.com")))
            .expect("create");

        let unchanged = db
            .transaction(|tx| {
                update(
                    tx,
                    &master,
                    &created.account.id,
                    &UpdateAccountInput::default(),
                )
            })
            .expect("no-op update");
        assert_eq!(unchanged.account.label, created.account.label);
        assert_eq!(unchanged.account.email, created.account.email);
        assert_eq!(unchanged.account.enabled, created.account.enabled);
        assert_eq!(unchanged.account.config, created.account.config);
        assert_eq!(unchanged.has_secret, created.has_secret);
    }

    #[test]
    fn update_of_a_missing_account_is_not_found() {
        let db = store();
        let master = key();
        let error = db
            .transaction(|tx| update(tx, &master, "missing", &UpdateAccountInput::default()))
            .expect_err("missing");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );
    }

    #[test]
    fn list_is_ordered_by_creation_time() {
        let db = store();
        let master = key();
        db.transaction(|tx| create(tx, &master, &input("first@example.com")))
            .expect("first");
        std::thread::sleep(std::time::Duration::from_millis(2));
        db.transaction(|tx| create(tx, &master, &input("second@example.com")))
            .expect("second");

        let accounts = db.read(list).expect("list");
        let emails: Vec<&str> = accounts
            .iter()
            .map(|record| record.account.email.as_str())
            .collect();
        assert_eq!(emails, ["first@example.com", "second@example.com"]);
    }

    #[test]
    fn send_config_is_parsed_from_a_direct_config_map() {
        let db = store();
        let master = key();
        let mut account = input("ntlm@example.com");
        account.provider = MailProvider::Ews;
        account.config = BTreeMap::from([
            (
                "ewsUrl".to_owned(),
                "https://exchange.example.com/EWS/Exchange.asmx".to_owned(),
            ),
            ("smtpHost".to_owned(), "smtp.example.com".to_owned()),
            ("smtpPort".to_owned(), "587".to_owned()),
            ("smtpSecure".to_owned(), "true".to_owned()),
            ("authMode".to_owned(), "ntlm".to_owned()),
        ]);

        let record = db
            .transaction(|tx| create(tx, &master, &account))
            .expect("create");
        let send = record.account.send.expect("parsed send config");
        assert_eq!(send.smtp_port, Some(587));
        assert!(send.smtp_secure);
        assert_eq!(send.auth_mode, MailAuthMode::Ntlm);
        assert_eq!(
            send.ews_url.as_deref(),
            Some("https://exchange.example.com/EWS/Exchange.asmx")
        );
    }

    #[test]
    fn set_last_sync_stamps_the_account() {
        let db = store();
        let master = key();
        let created = db
            .transaction(|tx| create(tx, &master, &input("me@example.com")))
            .expect("create");
        db.transaction(|tx| set_last_sync(tx, &created.account.id, "2026-11-12T03:00:00.000Z"))
            .expect("stamp");

        let record = db
            .read(|conn| get(conn, &created.account.id))
            .expect("get")
            .expect("account");
        assert_eq!(
            record.last_sync_at.as_deref(),
            Some("2026-11-12T03:00:00.000Z")
        );

        let entries = log(&db);
        assert_eq!(entries.len(), 2, "create insert plus one last-sync update");
        assert_eq!(entries[1].entity, "accounts");
        assert_eq!(entries[1].op, Op::Update);
        assert!(
            entries[1]
                .payload
                .contains("\"lastSyncAt\":\"2026-11-12T03:00:00.000Z\""),
            "the stamp is on the sync seam: {}",
            entries[1].payload
        );

        assert!(
            db.transaction(|tx| set_last_sync(tx, "missing", "2026-11-12T03:00:00.000Z"))
                .is_err()
        );
        assert_eq!(log(&db).len(), 2, "a failed stamp writes nothing");
    }

    fn seed_children(db: &Db, account: &str) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO folders (id, account_id, path, name, created_at, updated_at)
                 VALUES ('f1', ?1, 'INBOX', 'INBOX', 't', 't')",
                [account],
            )?;
            tx.execute(
                "INSERT INTO threads (id, account_id, created_at, updated_at)
                 VALUES ('th1', ?1, 't', 't')",
                [account],
            )?;
            tx.execute(
                "INSERT INTO messages (id, account_id, folder_id, thread_id, remote_key,
                                       sent_at, created_at, updated_at)
                 VALUES ('m1', ?1, 'f1', 'th1', 'imap:INBOX:1:1',
                         '2026-11-12T00:00:00.000Z', 't', 't')",
                [account],
            )?;
            tx.execute(
                "INSERT INTO attachments (id, message_id, created_at) VALUES ('a1', 'm1', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO tags (id, name, created_at, updated_at)
                 VALUES ('tg1', 'work', 't', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO mail_tags (message_id, tag_id, created_at)
                 VALUES ('m1', 'tg1', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO categories (id, name, created_at, updated_at)
                 VALUES ('c1', '工作', 't', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO mail_categories (message_id, category_id, created_at)
                 VALUES ('m1', 'c1', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO todos (id, title, owner, kind, evidence_quote,
                                    source_message_id, created_at, updated_at)
                 VALUES ('td1', 'plan', 'me', 'action', 'plan', 'm1', 't', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO drafts (id, account_id, message_json, saved_at, created_at)
                 VALUES ('d1', ?1, '{}', 't', 't')",
                [account],
            )?;
            tx.execute(
                "INSERT INTO outbox (id, account_id, message_json, created_at, updated_at)
                 VALUES ('o1', ?1, '{}', 't', 't')",
                [account],
            )?;
            tx.execute(
                "INSERT INTO sync_cursors (account_id, resource, value_json, updated_at)
                 VALUES (?1, 'imap', '{}', 't')",
                [account],
            )?;
            Ok(())
        })
        .expect("seed child rows");
    }

    #[test]
    fn delete_cascades_and_logs_every_removed_row() {
        let db = store();
        let master = key();
        let created = db
            .transaction(|tx| create(tx, &master, &input("me@example.com")))
            .expect("create");
        let id = created.account.id.clone();
        seed_children(&db, &id);

        assert!(db.transaction(|tx| delete(tx, &id)).expect("delete"));

        for table in [
            "folders",
            "threads",
            "messages",
            "attachments",
            "mail_tags",
            "mail_categories",
            "todos",
            "drafts",
            "outbox",
            "sync_cursors",
            "accounts",
        ] {
            let count: i64 = db
                .read(|conn| {
                    Ok(
                        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                            row.get(0)
                        })?,
                    )
                })
                .expect("count");
            assert_eq!(count, 0, "{table} must be emptied by the cascade");
        }

        let entities: Vec<String> = log(&db)
            .into_iter()
            .filter(|entry| entry.op == Op::Delete)
            .map(|entry| entry.entity)
            .collect();
        for entity in [
            "attachments",
            "mail_tags",
            "mail_categories",
            "todos",
            "messages",
            "threads",
            "folders",
            "drafts",
            "outbox",
            "sync_cursors",
            "accounts",
        ] {
            assert!(
                entities.iter().any(|seen| seen == entity),
                "missing delete row for {entity}"
            );
        }

        assert!(
            !db.transaction(|tx| delete(tx, &id)).expect("second delete"),
            "a missing account reports false"
        );
    }

    #[test]
    fn count_tracks_configured_accounts() {
        let db = store();
        let master = key();
        assert_eq!(db.read(count).expect("empty count"), 0);
        db.transaction(|tx| create(tx, &master, &input("me@example.com")))
            .expect("create");
        assert_eq!(db.read(count).expect("count"), 1);
    }
}
