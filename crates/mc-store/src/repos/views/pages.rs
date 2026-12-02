use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use mc_shared::api::{
    MessageListItem,
    m2_mail_actions::{Direction, Sort, ViewFilters},
    m2_views::{ThreadDetail, ViewPage, ViewRow},
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{FolderRecord, folders, resolve, thread_view};
use crate::cursor::page_limit;
use crate::db::Result;
use crate::repos::{mail, threads};

/// Filters shared by top-level rows and expansion.
#[derive(Default, Debug, Clone, Serialize)]
pub struct ViewQuery {
    pub filters: ViewFilters,
    pub sort: Sort,
    pub direction: Direction,
}

impl From<ViewFilters> for ViewQuery {
    fn from(filters: ViewFilters) -> Self {
        Self {
            filters,
            ..Self::default()
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Cursor {
    scope: String,
    sort_key: String,
    kind: String,
    id: String,
}

impl Cursor {
    fn read(encoded: Option<&str>, scope: &str) -> Option<Self> {
        let encoded = encoded.filter(|value| value.len() <= 4_096)?;
        let candidate: Self =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()?;
        (candidate.scope == scope
            && !candidate.id.is_empty()
            && matches!(candidate.kind.as_str(), "message" | "thread"))
        .then_some(candidate)
    }
}

fn scope_value(folders: &[FolderRecord], query: &ViewQuery) -> Value {
    let mut sources: Vec<_> = folders
        .iter()
        .map(|folder| {
            (
                &folder.id,
                query.filters.threaded.unwrap_or(folder.threaded),
            )
        })
        .collect();
    sources.sort_unstable();
    json!(sources)
}

const MATCHED: &str = "WITH scope AS (
    SELECT json_extract(value,'$[0]') AS folder_id, json_extract(value,'$[1]') AS threaded
    FROM json_each(?1)
), filters AS (
    SELECT json_extract(?2,'$.search') AS search,
           json_extract(?2,'$.categoryIds') AS categories,
           json_extract(?2,'$.unreadOnly') AS unread_only,
           json_extract(?2,'$.starredOnly') AS starred_only,
           json_extract(?2,'$.contactOnly') AS contact_only,
           json_extract(?2,'$.taggedOnly') AS tagged_only,
           json_extract(?2,'$.hasAttachments') AS attachment_only,
           json_extract(?2,'$.from') AS sender,
           json_extract(?2,'$.to') AS recipient,
           json_extract(?2,'$.subject') AS subject,
           json_extract(?2,'$.body') AS body
), matched AS (
    SELECT m.id, m.thread_id, m.account_id, m.is_read, t.ignored,
           coalesce(f.path, 'INBOX') AS path,
           substr(m.sent_at,1,19) || rtrim(substr(m.sent_at,20),'.0Z') AS stamp,
           CASE WHEN s.threaded = 1 AND t.id IS NOT NULL THEN 'thread' ELSE 'message' END AS kind
      FROM messages m
      LEFT JOIN folders f ON f.id = m.folder_id AND f.account_id = m.account_id
      LEFT JOIN scope s ON s.folder_id = f.id
      LEFT JOIN threads t ON t.id = m.thread_id AND t.account_id = m.account_id
      CROSS JOIN filters q
     WHERE (?1 IS NULL OR s.folder_id IS NOT NULL)
       AND (q.unread_only = 0 OR m.is_read = 0)
       AND (q.starred_only = 0 OR m.is_starred = 1)
       AND (q.attachment_only = 0 OR m.has_attachments = 1)
       AND (q.contact_only = 0 OR EXISTS (
           SELECT 1 FROM contact_emails WHERE email_key = mail_contact_key(m.from_email)
       ))
       AND (q.tagged_only = 0 OR EXISTS (SELECT 1 FROM mail_tags WHERE message_id = m.id)
            OR EXISTS (SELECT 1 FROM mail_categories WHERE message_id = m.id))
       AND (q.search IS NULL OR instr(lower(m.subject), lower(q.search)) > 0
            OR instr(lower(m.from_email), lower(q.search)) > 0
            OR instr(lower(coalesce(m.from_name, '')), lower(q.search)) > 0
            OR instr(lower(m.body_text), lower(q.search)) > 0)
       AND (q.sender IS NULL OR instr(lower(m.from_email), lower(q.sender)) > 0
            OR instr(lower(coalesce(m.from_name, '')), lower(q.sender)) > 0)
       AND (q.recipient IS NULL OR EXISTS (
           SELECT 1 FROM json_each(m.to_json) WHERE instr(lower(value), lower(q.recipient)) > 0
           UNION ALL
           SELECT 1 FROM json_each(m.cc_json) WHERE instr(lower(value), lower(q.recipient)) > 0
       ))
       AND (q.subject IS NULL OR instr(lower(m.subject), lower(q.subject)) > 0)
       AND (q.body IS NULL OR instr(lower(m.body_text), lower(q.body)) > 0)
       AND (q.categories = '[]' OR EXISTS (
           SELECT 1 FROM mail_categories c JOIN json_each(q.categories) filter ON filter.value = c.category_id
            WHERE c.message_id = m.id
       ))
)";

/// Snapshots the matching message IDs without a page or thread-row limit.
///
/// # Errors
/// Returns a store error if the view or its matching messages cannot be read.
pub fn matching_ids(conn: &Connection, id: &str, query: &ViewQuery) -> Result<Option<Vec<String>>> {
    let Some(folders) = resolve(conn, id)? else {
        return Ok(None);
    };
    let sources = scope_value(&folders, query);
    let sql = format!(
        "{MATCHED} SELECT id FROM matched WHERE ?3 OR coalesce(ignored,0) = 0 ORDER BY id ASC"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(
        params![
            sources.to_string(),
            json!(query.filters).to_string(),
            query.filters.include_ignored,
        ],
        |row| row.get(0),
    )?;
    Ok(Some(rows.collect::<std::result::Result<_, _>>()?))
}

/// Loads a bounded page after applying folder scope, filters and thread projection.
///
/// # Errors
/// Returns a store error if the view or its page cannot be read.
pub fn page(
    conn: &Connection,
    id: &str,
    query: &ViewQuery,
    limit: Option<u32>,
    encoded: Option<&str>,
) -> Result<Option<ViewPage>> {
    let Some(folders) = resolve(conn, id)? else {
        return Ok(None);
    };
    let sources = scope_value(&folders, query);
    let scope = URL_SAFE_NO_PAD.encode(Sha256::digest(json!([id, sources, query]).to_string()));
    let cursor = Cursor::read(encoded, &scope);
    let limit = page_limit(limit);
    let key = match query.sort {
        Sort::SentAt => "r.stamp",
        Sort::From => "mail_sort_key(coalesce(nullif(trim(m.from_name), ''), m.from_email))",
        Sort::Subject => "mail_sort_key(m.subject)",
    };
    let (comparison, direction) = match query.direction {
        Direction::Asc => (">", "ASC"),
        Direction::Desc => ("<", "DESC"),
    };
    let sql = format!(
        "{MATCHED}, grouped AS (
        SELECT *, CASE kind WHEN 'thread' THEN thread_id ELSE id END AS group_id
          FROM matched WHERE ?3 OR coalesce(ignored,0) = 0
    ), ranked AS (
        SELECT *, row_number() OVER group_time AS newest,
                  count(*) OVER group_members AS member_count,
                  sum(is_read = 0) OVER group_members AS unread
          FROM grouped
        WINDOW group_members AS (PARTITION BY kind, group_id),
               group_time AS (group_members ORDER BY stamp DESC, id DESC)
    )
    SELECT m.*, r.path AS view_path, r.kind AS view_kind, r.group_id, {key} AS view_sort_key,
           r.ignored, r.member_count, r.unread
      FROM ranked r JOIN messages m ON m.id = r.id
     WHERE r.newest = 1 AND (?4 IS NULL OR (view_sort_key,r.kind,r.group_id) {comparison} (?4,?5,?6))
     ORDER BY view_sort_key {direction}, r.kind {direction}, r.group_id {direction} LIMIT ?7"
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params![
        sources.to_string(),
        json!(query.filters).to_string(),
        query.filters.include_ignored,
        cursor.as_ref().map(|item| item.sort_key.as_str()),
        cursor.as_ref().map(|item| item.kind.as_str()),
        cursor.as_ref().map(|item| item.id.as_str()),
        i64::from(limit) + 1,
    ])?;
    let mut batch = Vec::new();
    while let Some(row) = rows.next()? {
        batch.push((
            mail::from_row(row)?,
            row.get::<_, String>("view_path")?,
            row.get::<_, String>("view_kind")?,
            row.get::<_, String>("group_id")?,
            row.get::<_, String>("view_sort_key")?,
            row.get::<_, Option<bool>>("ignored")?.unwrap_or_default(),
            row.get::<_, u32>("member_count")?,
            row.get::<_, u32>("unread")?,
        ));
    }
    let maximum = usize::try_from(limit).unwrap_or(200);
    let has_next = batch.len() > maximum;
    batch.truncate(maximum);
    let next_cursor = batch
        .last()
        .filter(|_| has_next)
        .map(|(_, _, kind, id, stamp, _, _, _)| {
            URL_SAFE_NO_PAD.encode(
                json!(Cursor {
                    scope,
                    sort_key: stamp.clone(),
                    kind: kind.clone(),
                    id: id.clone()
                })
                .to_string(),
            )
        });
    let ids = batch
        .iter()
        .map(|(message, ..)| message.id.clone())
        .collect::<Vec<_>>();
    let mut categories = mail::category_ids_for(conn, &ids)?;
    let items = batch
        .into_iter()
        .map(
            |(message, path, kind, id, _, ignored, message_count, unread)| {
                let mut latest =
                    message.to_list_item(&path, categories.remove(&message.id).unwrap_or_default());
                latest.is_starred = Some(message.is_starred);
                if kind == "thread" {
                    ViewRow::Thread {
                        id,
                        account_id: message.account_id,
                        latest,
                        message_count,
                        unread,
                        ignored,
                    }
                } else {
                    ViewRow::Message { message: latest }
                }
            },
        )
        .collect();
    Ok(Some(ViewPage { items, next_cursor }))
}

/// Reads conversation members; a scoped expansion uses the same match as its parent row.
///
/// # Errors
/// Returns a store error when a thread or its members cannot be read.
pub fn thread_members(
    conn: &Connection,
    id: &str,
    folder_id: Option<&str>,
    view_id: Option<&str>,
    query: &ViewQuery,
) -> Result<Option<ThreadDetail>> {
    let Some(thread) = threads::get(conn, id)? else {
        return Ok(None);
    };
    let sources = match (folder_id, view_id) {
        (Some(folder_id), _) => {
            let Some(folder) = folders::by_id(conn, folder_id)?
                .filter(|folder| folder.account_id == thread.account_id)
            else {
                return Ok(None);
            };
            Some(scope_value(&[folder], query).to_string())
        }
        (_, Some(view_id)) => {
            let Some(folders) = resolve(conn, view_id)? else {
                return Ok(None);
            };
            if !folders
                .iter()
                .any(|folder| folder.account_id == thread.account_id)
            {
                return Ok(None);
            }
            Some(scope_value(&folders, query).to_string())
        }
        (None, None) => None,
    };
    let sql = format!("{MATCHED}
        SELECT m.*, matched.path AS view_path FROM matched JOIN messages m ON m.id = matched.id
         WHERE matched.thread_id = ?3 AND matched.account_id = ?4 AND (NOT ?5 OR matched.kind = 'thread')
         ORDER BY matched.stamp ASC, matched.id ASC");
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params![
        sources,
        json!(query.filters).to_string(),
        id,
        &thread.account_id,
        view_id.is_some()
    ])?;
    let mut members = Vec::new();
    while let Some(row) = rows.next()? {
        members.push((mail::from_row(row)?, row.get::<_, String>("view_path")?));
    }
    let ids = members
        .iter()
        .map(|(message, _)| message.id.clone())
        .collect::<Vec<_>>();
    let mut items: Vec<MessageListItem> = Vec::with_capacity(ids.len());
    for (keys, batch) in ids.chunks(200).zip(members.chunks(200)) {
        let mut categories = mail::category_ids_for(conn, keys)?;
        items.extend(batch.iter().map(|(message, path)| {
            let mut item =
                message.to_list_item(path, categories.remove(&message.id).unwrap_or_default());
            item.is_starred = Some(message.is_starred);
            item
        }));
    }
    Ok(Some(ThreadDetail {
        thread: thread_view(thread),
        items,
    }))
}
