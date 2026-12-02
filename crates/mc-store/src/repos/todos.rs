//! Tasks/todos repository.
//!
//! A todo is one extracted (or manually entered) action item. The schema keeps
//! the extracted shape whole — `owner`, `kind`, `status`, `origin`,
//! `evidence_quote`, the resolved `due_at` / `start_at` / `window_end` triple
//! and the timezone they were resolved in — because `GET /api/tasks` serves it
//! verbatim (`docs/rust/API_CONTRACT.md` §6.1).
//!
//! Two columns deserve a note:
//!
//! * `origin` stores the source message's [`BroadcastKind`] (`personal` /
//!   `broadcast` / `uncertain`). It is the frozen `Task.origin`, so
//!   `includeBroadcast=false` can filter on it directly; an insert with no
//!   verdict falls back to `uncertain` rather than inventing a side.
//! * `start_at` is `TaskTime.windowStart` on the wire; `window_end` stays
//!   `windowEnd`. The two names differ because the C3 task-scope extension calls
//!   the field `task.start_at`.
//!
//! Dates are never computed here: the deterministic resolver decides them and
//! the writer passes them in. Writes append exactly one `change_log` row inside
//! the caller's transaction (AC-M1-21), and an `update` that changes nothing
//! writes nothing. [`create_extracted_idempotent`] stores the verbatim evidence
//! and returns the existing row for a repeated `(source_message_id, title)`.
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction
//! [`BroadcastKind`]: mc_shared::domain::BroadcastKind

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use uuid::Uuid;

use mc_shared::api::{BulkDecision, TaskCounts, TaskListQuery, TaskListResponse, UpdateTaskInput};
use mc_shared::domain::{BroadcastKind, Task, TaskKind, TaskOwner, TaskStatus, TaskTime};

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

/// Change-log entity name for todo rows.
const ENTITY: &str = "todos";

const COLUMNS: &str = "id, user_id, title, detail, owner, owner_name, kind, status, origin,
                       confidence, evidence_quote, source_message_id, thread_id, time_phrase,
                       due_at, start_at, window_end, timezone, time_confidence, created_at,
                       updated_at";

/// A new todo, as the extraction pipeline (or a manual entry) produces it.
///
/// The store owns the id, the `candidate` status and the timestamps; the writer
/// owns every semantic field, including the resolved time.
#[derive(Debug, Clone, PartialEq)]
pub struct NewTodo {
    /// One-line imperative title; unique per source message.
    pub title: String,
    /// Optional supporting detail.
    pub detail: Option<String>,
    /// Who is supposed to act.
    pub owner: TaskOwner,
    /// Name of the owner when `owner = other`.
    pub owner_name: Option<String>,
    /// Time shape.
    pub kind: TaskKind,
    /// The source message's broadcast verdict (`Task.origin`).
    pub origin: BroadcastKind,
    /// Extraction confidence, `0..=1`.
    pub confidence: f64,
    /// Verbatim justifying sentence.
    pub evidence_quote: String,
    /// Local id of the message the todo was extracted from.
    pub source_message_id: String,
    /// Thread of the source message, when known.
    pub thread_id: Option<String>,
    /// The literal time phrase the model found.
    pub time_phrase: Option<String>,
    /// Resolved due date (RFC 3339 UTC).
    pub due_at: Option<String>,
    /// Resolved window start / `TaskTime.windowStart` (RFC 3339 UTC).
    pub start_at: Option<String>,
    /// Resolved window end (RFC 3339 UTC).
    pub window_end: Option<String>,
    /// IANA zone the phrase was resolved in.
    pub timezone: Option<String>,
    /// Resolver confidence, `0..=1`.
    pub time_confidence: Option<f64>,
}

/// One todo row, with dates kept separate until they become [`TaskTime`].
#[derive(Debug, Clone)]
struct TodoRow {
    id: String,
    user_id: String,
    title: String,
    detail: Option<String>,
    owner: TaskOwner,
    owner_name: Option<String>,
    kind: TaskKind,
    status: TaskStatus,
    origin: BroadcastKind,
    confidence: f64,
    evidence_quote: String,
    source_message_id: String,
    thread_id: Option<String>,
    time_phrase: Option<String>,
    due_at: Option<String>,
    start_at: Option<String>,
    window_end: Option<String>,
    timezone: Option<String>,
    time_confidence: Option<f64>,
    created_at: String,
    updated_at: String,
}

impl TodoRow {
    fn from_row(row: &Row<'_>) -> Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            user_id: row.get("user_id")?,
            title: row.get("title")?,
            detail: row.get("detail")?,
            owner: owner_from_db(&row.get::<_, String>("owner")?)?,
            owner_name: row.get("owner_name")?,
            kind: kind_from_db(&row.get::<_, String>("kind")?)?,
            status: status_from_db(&row.get::<_, String>("status")?)?,
            origin: origin_from_db(&row.get::<_, String>("origin")?)?,
            confidence: row.get("confidence")?,
            evidence_quote: row.get("evidence_quote")?,
            source_message_id: row.get("source_message_id")?,
            thread_id: row.get("thread_id")?,
            time_phrase: row.get("time_phrase")?,
            due_at: row.get("due_at")?,
            start_at: row.get("start_at")?,
            window_end: row.get("window_end")?,
            timezone: row.get("timezone")?,
            time_confidence: row.get("time_confidence")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        })
    }

    fn to_task(&self) -> Task {
        Task {
            id: self.id.clone(),
            user_id: self.user_id.clone(),
            title: self.title.clone(),
            detail: self.detail.clone(),
            owner: self.owner,
            owner_name: self.owner_name.clone(),
            kind: self.kind,
            status: self.status,
            origin: self.origin,
            confidence: self.confidence,
            evidence_quote: self.evidence_quote.clone(),
            source_email_id: self.source_message_id.clone(),
            thread_id: self.thread_id.clone(),
            time: self.time(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }

    /// `TaskTime` exists only when the row carries at least one date or phrase;
    /// a dated row without a stored zone resolved against UTC, which is the
    /// store's timestamp convention.
    fn time(&self) -> Option<TaskTime> {
        let has_time = self.time_phrase.is_some()
            || self.due_at.is_some()
            || self.start_at.is_some()
            || self.window_end.is_some();
        if !has_time {
            return None;
        }
        Some(TaskTime {
            phrase: self.time_phrase.clone(),
            due_at: self.due_at.clone(),
            window_start: self.start_at.clone(),
            window_end: self.window_end.clone(),
            timezone: self.timezone.clone().unwrap_or_else(|| "UTC".to_owned()),
            confidence: self.time_confidence.unwrap_or(0.0),
        })
    }
}

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

fn owner_wire(owner: TaskOwner) -> &'static str {
    match owner {
        TaskOwner::Me => "me",
        TaskOwner::Other => "other",
        TaskOwner::Unassigned => "unassigned",
        TaskOwner::Everyone => "everyone",
    }
}

fn owner_from_db(value: &str) -> Result<TaskOwner> {
    match value {
        "me" => Ok(TaskOwner::Me),
        "other" => Ok(TaskOwner::Other),
        "unassigned" => Ok(TaskOwner::Unassigned),
        "everyone" => Ok(TaskOwner::Everyone),
        other => Err(StoreError::Data(format!(
            "unknown todo owner stored: {other}"
        ))),
    }
}

fn kind_wire(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::Action => "action",
        TaskKind::Deadline => "deadline",
        TaskKind::Window => "window",
    }
}

fn kind_from_db(value: &str) -> Result<TaskKind> {
    match value {
        "action" => Ok(TaskKind::Action),
        "deadline" => Ok(TaskKind::Deadline),
        "window" => Ok(TaskKind::Window),
        other => Err(StoreError::Data(format!(
            "unknown todo kind stored: {other}"
        ))),
    }
}

fn status_wire(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Candidate => "candidate",
        TaskStatus::Confirmed => "confirmed",
        TaskStatus::Dismissed => "dismissed",
        TaskStatus::Done => "done",
    }
}

fn status_from_db(value: &str) -> Result<TaskStatus> {
    match value {
        "candidate" => Ok(TaskStatus::Candidate),
        "confirmed" => Ok(TaskStatus::Confirmed),
        "dismissed" => Ok(TaskStatus::Dismissed),
        "done" => Ok(TaskStatus::Done),
        other => Err(StoreError::Data(format!(
            "unknown todo status stored: {other}"
        ))),
    }
}

fn origin_wire(origin: BroadcastKind) -> &'static str {
    match origin {
        BroadcastKind::Personal => "personal",
        BroadcastKind::Broadcast => "broadcast",
        BroadcastKind::Uncertain => "uncertain",
    }
}

fn origin_from_db(value: &str) -> Result<BroadcastKind> {
    match value {
        "personal" => Ok(BroadcastKind::Personal),
        "broadcast" => Ok(BroadcastKind::Broadcast),
        "uncertain" => Ok(BroadcastKind::Uncertain),
        other => Err(StoreError::Data(format!(
            "unknown todo origin stored: {other}"
        ))),
    }
}

/// Normalises an optional text field: blank text and an explicit `None` both
/// mean "no value", so the API never stores an empty string where it promises
/// `null`.
fn normalise_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn validate_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() {
        return Err(StoreError::Data("todo title must not be empty".to_owned()));
    }
    Ok(title.to_owned())
}

fn validate_confidence(label: &str, value: f64) -> Result<()> {
    if (0.0..=1.0).contains(&value) {
        return Ok(());
    }
    Err(StoreError::Data(format!(
        "{label} must be between 0 and 1, got {value}"
    )))
}

/// Validates an ISO 8601 instant; the store never invents dates, so a malformed
/// one is a caller bug worth refusing instead of persisting.
fn validate_instant(label: &str, value: &str) -> Result<()> {
    mc_shared::time::parse_instant(value).map_err(|error| {
        StoreError::Data(format!("{label} must be RFC 3339, got `{value}`: {error}"))
    })?;
    Ok(())
}

fn task_payload(task: &Task) -> Result<String> {
    serde_json::to_string(task)
        .map_err(|error| StoreError::Data(format!("todo cannot be serialised: {error}")))
}

fn query_one(conn: &Connection, id: &str) -> Result<Option<TodoRow>> {
    let mut statement = conn.prepare(&format!("SELECT {COLUMNS} FROM todos WHERE id = ?1"))?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(TodoRow::from_row(row)?)),
        None => Ok(None),
    }
}

/// Reads one todo; `None` when the id is unknown.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read and
/// [`StoreError::Data`] for a stored enum outside the schema's CHECK.
pub fn get(conn: &Connection, id: &str) -> Result<Option<Task>> {
    Ok(query_one(conn, id)?.as_ref().map(TodoRow::to_task))
}

/// Counts every todo by status — over ALL rows, never over a filtered page
/// (`GET /api/tasks` §6.1).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read and
/// [`StoreError::Data`] for a stored status outside the schema's CHECK.
pub fn counts(conn: &Connection) -> Result<TaskCounts> {
    let mut statement = conn.prepare("SELECT status, COUNT(*) FROM todos GROUP BY status")?;
    let mut rows = statement.query([])?;
    let mut counts = TaskCounts::default();
    while let Some(row) = rows.next()? {
        let status: String = row.get(0)?;
        let count: i64 = row.get(1)?;
        let count = u32::try_from(count)
            .map_err(|_| StoreError::Data("todo count does not fit in u32".to_owned()))?;
        match status_from_db(&status)? {
            TaskStatus::Candidate => counts.candidate = count,
            TaskStatus::Confirmed => counts.confirmed = count,
            TaskStatus::Dismissed => counts.dismissed = count,
            TaskStatus::Done => counts.done = count,
        }
    }
    Ok(counts)
}

/// Lists todos for `GET /api/tasks`: closed interval on
/// `COALESCE(due_at, start_at, created_at)`, optional status, optional
/// broadcast inclusion, ordered the same way (§6.1). `counts` is global.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a malformed `from`/`to` instant and
/// [`StoreError::Sqlite`] when rows cannot be read.
pub fn list(conn: &Connection, query: &TaskListQuery) -> Result<TaskListResponse> {
    let mut clauses: Vec<&str> = Vec::new();
    let mut bindings: Vec<String> = Vec::new();
    if let Some(status) = query.status {
        clauses.push("status = ?");
        bindings.push(status_wire(status).to_owned());
    }
    if let Some(from) = &query.from {
        validate_instant("from", from)?;
        clauses.push("COALESCE(due_at, start_at, created_at) >= ?");
        bindings.push(from.clone());
    }
    if let Some(to) = &query.to {
        validate_instant("to", to)?;
        clauses.push("COALESCE(due_at, start_at, created_at) <= ?");
        bindings.push(to.clone());
    }
    if query.include_broadcast == Some(false) {
        clauses.push("origin <> 'broadcast'");
    }
    let filter = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };

    let sql = format!(
        "SELECT {COLUMNS} FROM todos{filter}
          ORDER BY COALESCE(due_at, start_at, created_at) ASC, created_at ASC"
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(bindings.iter()))?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        items.push(TodoRow::from_row(row)?.to_task());
    }
    Ok(TaskListResponse {
        items,
        counts: counts(conn)?,
    })
}

/// Inserts one todo in `candidate` state and appends its insert change row.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank title/evidence quote, an out-of-range
/// confidence or a malformed instant; [`StoreError::Conflict`] when the source
/// message already carries a todo with the same title; and
/// [`StoreError::Sqlite`] when the insert fails.
pub fn create(conn: &Connection, todo: &NewTodo) -> Result<Task> {
    insert(conn, todo, todo.evidence_quote.trim(), false)
}

fn insert(
    conn: &Connection,
    todo: &NewTodo,
    evidence_quote: &str,
    evidence_verified: bool,
) -> Result<Task> {
    let title = validate_title(&todo.title)?;
    if evidence_quote.trim().is_empty() {
        return Err(StoreError::Data(
            "todo evidence quote must not be empty".to_owned(),
        ));
    }
    validate_confidence("todo confidence", todo.confidence)?;
    if let Some(confidence) = todo.time_confidence {
        validate_confidence("todo time confidence", confidence)?;
    }
    for (label, value) in [
        ("dueAt", todo.due_at.as_deref()),
        ("windowStart", todo.start_at.as_deref()),
        ("windowEnd", todo.window_end.as_deref()),
    ] {
        if let Some(value) = value {
            validate_instant(label, value)?;
        }
    }

    let id = Uuid::new_v4().to_string();
    let now = now_iso();
    conn.execute(
        "INSERT INTO todos
                (id, user_id, title, detail, owner, owner_name, kind, status, origin,
                 confidence, evidence_quote, evidence_verified, source_message_id, thread_id,
                 time_phrase, due_at, start_at, window_end, timezone, time_confidence,
                 created_at, updated_at)
         VALUES (?1, 'local', ?2, ?3, ?4, ?5, ?6, 'candidate', ?7, ?8, ?9, ?10, ?11, ?12,
                 ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?19)",
        params![
            &id,
            &title,
            normalise_text(todo.detail.as_deref()),
            owner_wire(todo.owner),
            normalise_text(todo.owner_name.as_deref()),
            kind_wire(todo.kind),
            origin_wire(todo.origin),
            todo.confidence,
            evidence_quote,
            evidence_verified,
            &todo.source_message_id,
            &todo.thread_id,
            normalise_text(todo.time_phrase.as_deref()),
            &todo.due_at,
            &todo.start_at,
            &todo.window_end,
            normalise_text(todo.timezone.as_deref()),
            todo.time_confidence,
            &now,
        ],
    )
    .map_err(|error| match error {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            StoreError::Conflict(format!(
                "message {} already has a todo titled `{title}`",
                todo.source_message_id
            ))
        }
        other => StoreError::Sqlite(other),
    })?;

    let task = query_one(conn, &id)?
        .ok_or_else(|| StoreError::Data("the created todo could not be read back".to_owned()))?
        .to_task();
    change_log::append(conn, ENTITY, &task.id, Op::Insert, &task_payload(&task)?)?;
    Ok(task)
}

/// Like [`create`], with the existing todo and `false` returned for a repeated
/// `(source_message_id, title)`.
///
/// # Errors
///
/// Returns whatever [`create`] returns, except for a duplicate title on the
/// same source message.
pub fn create_idempotent(conn: &Connection, todo: &NewTodo) -> Result<(Task, bool)> {
    insert_idempotent(conn, todo, todo.evidence_quote.trim(), false)
}

/// Inserts an extracted todo with the exact evidence quote and its verification
/// flag. A retry returns the original todo and `false` without writing.
///
/// Run inside [`Db::transaction`] so the todo and its change-log entry commit
/// together. The verification flag is stored locally in the todo row.
///
/// # Errors
///
/// Returns whatever [`create`] returns, except for a duplicate title on the
/// same source message.
pub fn create_extracted_idempotent(
    conn: &Connection,
    todo: &NewTodo,
    evidence_verified: bool,
) -> Result<(Task, bool)> {
    insert_idempotent(conn, todo, &todo.evidence_quote, evidence_verified)
}

fn insert_idempotent(
    conn: &Connection,
    todo: &NewTodo,
    evidence_quote: &str,
    evidence_verified: bool,
) -> Result<(Task, bool)> {
    let title = validate_title(&todo.title)?;
    let existing: Option<String> = conn
        .query_row(
            "SELECT id FROM todos WHERE source_message_id = ?1 AND title = ?2",
            params![&todo.source_message_id, &title],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        let task = query_one(conn, &id)?
            .ok_or_else(|| StoreError::Data("the existing todo could not be read back".to_owned()))?
            .to_task();
        return Ok((task, false));
    }
    Ok((insert(conn, todo, evidence_quote, evidence_verified)?, true))
}

/// Applies `PATCH /api/tasks/:id` (§6.2): absent fields keep their value,
/// `Some(None)` clears a nullable one, and a patch that changes nothing writes
/// nothing. Returns `None` when the id is unknown (the API maps that to 404).
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank title or a malformed instant and
/// [`StoreError::Sqlite`] when the update fails.
pub fn update(conn: &Connection, id: &str, patch: &UpdateTaskInput) -> Result<Option<Task>> {
    let Some(existing) = query_one(conn, id)? else {
        return Ok(None);
    };
    let title = match &patch.title {
        Some(title) => validate_title(title)?,
        None => existing.title.clone(),
    };
    let detail = match &patch.detail {
        Some(detail) => normalise_text(detail.as_deref()),
        None => existing.detail.clone(),
    };
    let status = patch.status.unwrap_or(existing.status);
    let due_at = match &patch.due_at {
        Some(value) => value.clone(),
        None => existing.due_at.clone(),
    };
    let start_at = match &patch.window_start {
        Some(value) => value.clone(),
        None => existing.start_at.clone(),
    };
    let window_end = match &patch.window_end {
        Some(value) => value.clone(),
        None => existing.window_end.clone(),
    };
    for (label, value) in [
        ("dueAt", due_at.as_deref()),
        ("windowStart", start_at.as_deref()),
        ("windowEnd", window_end.as_deref()),
    ] {
        if let Some(value) = value {
            validate_instant(label, value)?;
        }
    }
    if title == existing.title
        && detail == existing.detail
        && status == existing.status
        && due_at == existing.due_at
        && start_at == existing.start_at
        && window_end == existing.window_end
    {
        return Ok(Some(existing.to_task()));
    }

    conn.execute(
        "UPDATE todos
            SET title = ?1, detail = ?2, status = ?3, due_at = ?4, start_at = ?5,
                window_end = ?6, updated_at = ?7
          WHERE id = ?8",
        params![
            &title,
            &detail,
            status_wire(status),
            &due_at,
            &start_at,
            &window_end,
            now_iso(),
            id
        ],
    )?;
    let updated = query_one(conn, id)?
        .ok_or_else(|| StoreError::Data("the updated todo could not be read back".to_owned()))?
        .to_task();
    change_log::append(
        conn,
        ENTITY,
        &updated.id,
        Op::Update,
        &task_payload(&updated)?,
    )?;
    Ok(Some(updated))
}

/// Applies a bulk confirm/dismiss (§6.3): duplicates are folded, unknown ids are
/// ignored, a todo already in the target state is neither rewritten nor logged,
/// and only actually changed todos are returned — in request order.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when a read or write fails.
pub fn decide_bulk(conn: &Connection, ids: &[String], decision: BulkDecision) -> Result<Vec<Task>> {
    let target = match decision {
        BulkDecision::Confirm => TaskStatus::Confirmed,
        BulkDecision::Dismiss => TaskStatus::Dismissed,
    };
    let mut updated = Vec::new();
    for id in ids {
        if updated.iter().any(|task: &Task| &task.id == id) {
            continue;
        }
        let Some(existing) = query_one(conn, id)? else {
            continue;
        };
        if existing.status == target {
            continue;
        }
        conn.execute(
            "UPDATE todos SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status_wire(target), now_iso(), id.as_str()],
        )?;
        let task = query_one(conn, id)?
            .ok_or_else(|| StoreError::Data("the updated todo could not be read back".to_owned()))?
            .to_task();
        change_log::append(conn, ENTITY, &task.id, Op::Update, &task_payload(&task)?)?;
        updated.push(task);
    }
    Ok(updated)
}

/// Deletes one todo and appends its delete row; `false` when the id is unknown.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the delete fails.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    if query_one(conn, id)?.is_none() {
        return Ok(false);
    }
    super::task_labels::clear_task(conn, id)?;
    conn.execute("DELETE FROM todos WHERE id = ?1", [id])?;
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Delete,
        &serde_json::json!({"id": id}).to_string(),
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("change log")
    }

    fn mail_fixture(db: &Db) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                 VALUES ('a', 'imap', 'work', 'me@example.com', '{}',
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                [],
            )?;
            for (id, key) in [("m1", "imap:INBOX:1:1"), ("m2", "imap:INBOX:1:2")] {
                tx.execute(
                    "INSERT INTO messages (id, account_id, remote_key, subject, from_email,
                                           sent_at, created_at, updated_at)
                     VALUES (?1, 'a', ?2, 's', 'a@example.com',
                             '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z',
                             '2026-11-12T00:00:00.000Z')",
                    params![id, key],
                )?;
            }
            Ok(())
        })
        .expect("fixtures");
    }

    fn todo(message_id: &str, title: &str) -> NewTodo {
        NewTodo {
            title: title.to_owned(),
            detail: Some("细节".to_owned()),
            owner: TaskOwner::Me,
            owner_name: None,
            kind: TaskKind::Deadline,
            origin: BroadcastKind::Personal,
            confidence: 0.8,
            evidence_quote: "请在周五前提交".to_owned(),
            source_message_id: message_id.to_owned(),
            thread_id: None,
            time_phrase: Some("周五下班前".to_owned()),
            due_at: Some("2026-11-13T10:00:00.000Z".to_owned()),
            start_at: None,
            window_end: None,
            timezone: Some("Asia/Shanghai".to_owned()),
            time_confidence: Some(0.7),
        }
    }

    #[test]
    fn create_keeps_every_extracted_field_and_logs_the_wire_task() {
        let db = store();
        mail_fixture(&db);
        let task = db
            .transaction(|tx| create(tx, &todo("m1", "提交周报")))
            .expect("create");

        assert_eq!(task.title, "提交周报");
        assert_eq!(task.status, TaskStatus::Candidate);
        assert_eq!(task.origin, BroadcastKind::Personal);
        assert_eq!(task.owner, TaskOwner::Me);
        assert_eq!(task.confidence, 0.8);
        assert_eq!(task.user_id, "local");
        assert_eq!(task.source_email_id, "m1");
        let time = task.time.expect("dated task");
        assert_eq!(time.due_at.as_deref(), Some("2026-11-13T10:00:00.000Z"));
        assert_eq!(time.phrase.as_deref(), Some("周五下班前"));
        assert_eq!(time.timezone, "Asia/Shanghai");
        assert_eq!(time.confidence, 0.7);

        let entries = log(&db);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entity, "todos");
        assert_eq!(entries[0].entity_id, task.id);
        assert!(entries[0].payload.contains("\"sourceEmailId\":\"m1\""));
    }

    #[test]
    fn an_undated_todo_has_no_time_object_and_blank_text_is_null() {
        let db = store();
        mail_fixture(&db);
        let mut input = todo("m1", "回信");
        input.kind = TaskKind::Action;
        input.detail = Some("   ".to_owned());
        input.time_phrase = None;
        input.due_at = None;
        input.timezone = None;
        input.time_confidence = None;
        let task = db.transaction(|tx| create(tx, &input)).expect("create");
        assert_eq!(task.time, None);
        assert_eq!(task.detail, None);
    }

    #[test]
    fn a_duplicate_title_is_a_conflict_but_the_idempotent_insert_returns_it() {
        let db = store();
        mail_fixture(&db);
        let first = db
            .transaction(|tx| create(tx, &todo("m1", "提交周报")))
            .expect("first");

        let duplicate = db.transaction(|tx| create(tx, &todo("m1", "提交周报")));
        assert!(matches!(duplicate, Err(StoreError::Conflict(_))));

        let before = log(&db).len();
        let (again, created) = db
            .transaction(|tx| create_idempotent(tx, &todo("m1", "提交周报")))
            .expect("idempotent");
        assert!(!created);
        assert_eq!(again.id, first.id);
        assert_eq!(log(&db).len(), before, "the retry wrote nothing");

        let (other, created) = db
            .transaction(|tx| create_idempotent(tx, &todo("m2", "提交周报")))
            .expect("other message");
        assert!(created);
        assert_ne!(other.id, first.id, "the unique key includes the message");
    }

    #[test]
    fn extracted_evidence_is_verbatim_and_retries_keep_the_first_write() {
        let db = store();
        mail_fixture(&db);
        let quote = " \t请在周五前提交。\r\n\u{3000}";

        for (message_id, verified) in [("m1", true), ("m2", false)] {
            let mut input = todo(message_id, "提交周报");
            input.evidence_quote = quote.to_owned();
            let (first, created) = db
                .transaction(|tx| create_extracted_idempotent(tx, &input, verified))
                .expect("first extraction");
            assert!(created);
            assert_eq!(first.evidence_quote, quote);

            input.evidence_quote = "重试返回不同的证据".to_owned();
            let (retried, created) = db
                .transaction(|tx| create_extracted_idempotent(tx, &input, !verified))
                .expect("retry extraction");
            assert!(!created);
            assert_eq!(retried, first);

            let stored: (String, bool) = db
                .read(|conn| {
                    Ok(conn.query_row(
                        "SELECT evidence_quote, evidence_verified FROM todos WHERE id = ?1",
                        [&first.id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?)
                })
                .expect("stored evidence");
            assert_eq!(stored, (quote.to_owned(), verified));
        }

        let entries = log(&db);
        assert_eq!(entries.len(), 2);
        for entry in entries {
            assert_eq!(entry.op, Op::Insert);
            let wire: serde_json::Value = serde_json::from_str(&entry.payload).expect("wire task");
            assert_eq!(wire["evidenceQuote"], quote);
            assert!(wire.get("evidenceVerified").is_none());
        }
    }

    #[test]
    fn extracted_insert_rolls_back_when_change_logging_fails() {
        let db = store();
        mail_fixture(&db);
        db.transaction(|tx| {
            tx.execute_batch(
                "CREATE TEMP TRIGGER block_todo_change BEFORE INSERT ON change_log
                 WHEN NEW.entity = 'todos'
                 BEGIN SELECT RAISE(ABORT, 'simulated change log failure'); END;",
            )?;
            Ok(())
        })
        .expect("install trigger");

        let result =
            db.transaction(|tx| create_extracted_idempotent(tx, &todo("m1", "提交周报"), true));
        assert!(matches!(result, Err(StoreError::Sqlite(_))));
        assert_eq!(db.read(counts).expect("todo counts").candidate, 0);
        assert!(log(&db).is_empty());
    }

    #[test]
    fn invalid_values_are_refused_before_anything_is_written() {
        let db = store();
        mail_fixture(&db);
        db.transaction(|tx| {
            let mut blank = todo("m1", "  ");
            blank.title = "  ".to_owned();
            assert!(matches!(create(tx, &blank), Err(StoreError::Data(_))));

            let mut quoting = todo("m1", "无证据");
            quoting.evidence_quote = " ".to_owned();
            assert!(matches!(create(tx, &quoting), Err(StoreError::Data(_))));

            let mut confident = todo("m1", "太自信");
            confident.confidence = 1.5;
            assert!(matches!(create(tx, &confident), Err(StoreError::Data(_))));

            let mut dated = todo("m1", "坏日期");
            dated.due_at = Some("周五".to_owned());
            assert!(matches!(create(tx, &dated), Err(StoreError::Data(_))));
            Ok(())
        })
        .expect("every refusal is typed");
        assert!(log(&db).is_empty());
    }

    #[test]
    fn the_list_orders_by_resolved_time_and_filters_like_the_contract() {
        let db = store();
        mail_fixture(&db);
        let created_at = "2026-11-14T23:59:59.999Z";
        let due_at = "2026-12-01T00:00:00.000Z";
        let mut later = todo("m1", "后来的");
        later.due_at = Some(due_at.to_owned());
        later.start_at = Some(created_at.to_owned());
        let mut earlier = todo("m2", "更早的");
        earlier.kind = TaskKind::Window;
        earlier.due_at = None;
        earlier.start_at = Some("2026-11-01T00:00:00.000Z".to_owned());
        earlier.origin = BroadcastKind::Broadcast;
        let mut undated = todo("m2", "没有日期");
        undated.due_at = None;
        undated.start_at = None;
        undated.time_phrase = None;
        undated.kind = TaskKind::Action;

        db.transaction(|tx| {
            create(tx, &later)?;
            create(tx, &earlier)?;
            create(tx, &undated)?;
            tx.execute(
                "UPDATE todos SET created_at = ?1, updated_at = ?1",
                [created_at],
            )?;
            Ok(())
        })
        .expect("todos");

        let all = db
            .read(|conn| list(conn, &TaskListQuery::default()))
            .expect("all");
        assert_eq!(all.items.len(), 3);
        assert_eq!(all.items[0].title, "更早的");
        assert_eq!(all.counts.candidate, 3, "counts cover all rows");

        let ranked = db
            .read(|conn| {
                list(
                    conn,
                    &TaskListQuery {
                        status: Some(TaskStatus::Candidate),
                        from: Some("2026-11-15T00:00:00.000Z".to_owned()),
                        to: Some("2026-12-31T00:00:00.000Z".to_owned()),
                        include_broadcast: None,
                    },
                )
            })
            .expect("window");
        assert_eq!(ranked.items.len(), 1);
        assert_eq!(ranked.items[0].title, "后来的");

        let closed_window = db
            .read(|conn| {
                list(
                    conn,
                    &TaskListQuery {
                        from: Some(created_at.to_owned()),
                        to: Some(due_at.to_owned()),
                        ..TaskListQuery::default()
                    },
                )
            })
            .expect("closed window");
        let titles: Vec<_> = closed_window
            .items
            .iter()
            .map(|task| task.title.as_str())
            .collect();
        assert_eq!(titles, ["没有日期", "后来的"]);

        let personal = db
            .read(|conn| {
                list(
                    conn,
                    &TaskListQuery {
                        include_broadcast: Some(false),
                        ..TaskListQuery::default()
                    },
                )
            })
            .expect("personal");
        assert!(
            personal
                .items
                .iter()
                .all(|task| task.origin != BroadcastKind::Broadcast)
        );
        assert_eq!(personal.counts.candidate, 3);
    }

    #[test]
    fn update_is_partial_and_clears_nullable_fields_explicitly() {
        let db = store();
        mail_fixture(&db);
        let task = db
            .transaction(|tx| create(tx, &todo("m1", "提交周报")))
            .expect("create");

        let cleared = db
            .transaction(|tx| {
                update(
                    tx,
                    &task.id,
                    &UpdateTaskInput {
                        detail: Some(None),
                        due_at: Some(None),
                        status: Some(TaskStatus::Done),
                        ..UpdateTaskInput::default()
                    },
                )
            })
            .expect("update")
            .expect("exists");
        assert_eq!(cleared.detail, None, "an explicit null clears");
        assert_eq!(cleared.status, TaskStatus::Done, "done is a legal status");
        let time = cleared.time.clone().expect("the phrase still exists");
        assert_eq!(time.due_at, None, "clearing the due date keeps the phrase");

        let before = log(&db).len();
        let unchanged = db
            .transaction(|tx| update(tx, &task.id, &UpdateTaskInput::default()))
            .expect("empty patch");
        assert_eq!(unchanged, Some(cleared));
        assert_eq!(log(&db).len(), before, "the empty patch logged nothing");

        let unknown = db
            .transaction(|tx| update(tx, "nope", &UpdateTaskInput::default()))
            .expect("unknown");
        assert_eq!(unknown, None);
    }

    #[test]
    fn bulk_decisions_update_only_what_changes() {
        let db = store();
        mail_fixture(&db);
        let first = db
            .transaction(|tx| create(tx, &todo("m1", "一")))
            .expect("one");
        let second = db
            .transaction(|tx| create(tx, &todo("m1", "二")))
            .expect("two");
        db.transaction(|tx| {
            update(
                tx,
                &second.id,
                &UpdateTaskInput {
                    status: Some(TaskStatus::Confirmed),
                    ..UpdateTaskInput::default()
                },
            )
        })
        .expect("pre-confirm");

        let before = log(&db).len();
        let decided = db
            .transaction(|tx| {
                decide_bulk(
                    tx,
                    &[
                        first.id.clone(),
                        second.id.clone(),
                        first.id.clone(),
                        "gone".to_owned(),
                    ],
                    BulkDecision::Confirm,
                )
            })
            .expect("bulk");
        assert_eq!(
            decided.len(),
            1,
            "the already-confirmed row is not rewritten"
        );
        assert_eq!(decided[0].id, first.id);
        assert_eq!(decided[0].status, TaskStatus::Confirmed);
        assert_eq!(log(&db).len(), before + 1, "one row, one change_log entry");

        let dismissed = db
            .transaction(|tx| {
                decide_bulk(tx, std::slice::from_ref(&first.id), BulkDecision::Dismiss)
            })
            .expect("dismiss");
        assert_eq!(dismissed[0].status, TaskStatus::Dismissed);
        let counts = db.read(counts).expect("counts");
        assert_eq!(counts.confirmed, 1);
        assert_eq!(counts.dismissed, 1);
        assert_eq!(counts.candidate, 0);
    }

    #[test]
    fn delete_and_a_rolled_back_insert_leave_consistent_state() {
        let db = store();
        mail_fixture(&db);
        let failed: Result<Task> = db.transaction(|tx| {
            create(tx, &todo("m1", "回滚"))?;
            Err(StoreError::Data("simulated failure".to_owned()))
        });
        assert!(failed.is_err());
        assert!(log(&db).is_empty(), "the rolled-back insert logged nothing");

        let task = db
            .transaction(|tx| create(tx, &todo("m1", "保留")))
            .expect("create");
        assert!(db.transaction(|tx| delete(tx, &task.id)).expect("delete"));
        assert!(!db.transaction(|tx| delete(tx, &task.id)).expect("again"));
        assert!(db.read(|conn| get(conn, &task.id)).expect("get").is_none());
    }
}
