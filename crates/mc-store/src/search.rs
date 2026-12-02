//! Local full-text search over the cached mailbox (AC-M1-11).
//!
//! `messages_fts` is an FTS5 `trigram` index over subject, sender name, sender
//! address, recipients and body (migration 0001). The trigram tokenizer was
//! chosen because SQLite ships no CJK word segmenter: it gives substring
//! matching for Chinese and English alike and is case-insensitive for ASCII
//! (`docs/rust/API_CONTRACT.md` §5.2: "ASCII 大小写不敏感、CJK 子串").
//!
//! Two consequences shape this module:
//!
//! * FTS5 needs at least [`MIN_FTS_CHARS`] characters per term, so a shorter
//!   query uses the escaped `LIKE` fallback instead of the index;
//! * every user value is folded through [`crate::normalize`] and the whole
//!   query is wrapped in one FTS5 phrase, so FTS5 operators (`*`, `-`, `:`,
//!   `"`) and SQL wildcards (`%`, `_`) are literals — the reference
//!   implementation's `escapeLike`/`containsLike` contract
//!   (`packages/core/src/store/like.ts`).
//!
//! Paging is the frozen `(sentAt DESC, id DESC)` keyset of §1.5: it uses the
//! shared opaque cursor in [`crate::cursor`], so a concurrent insert lands at
//! the head of page one and can never duplicate or skip a row later. Results
//! join `messages_fts` back to `messages` on rowid, so a stale index row can
//! never surface a message that no longer exists.
//!
//! The module is the store half of `GET /api/messages?search=`; the HTTP layer
//! resolves `folder` role names with [`mail::resolve_folder_path`] before it
//! calls [`search`] (see [`SearchFilter::from_message_filter`]).

use std::collections::BTreeMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};

use mc_shared::api::MessageListItem;

use crate::cursor;
use crate::db::Result;
use crate::normalize;
use crate::repos::mail::{self, MessageFilter, MessagePage};

mod global;
pub use global::{
    GlobalSearchFilter, SearchScope, global_search, matches_local_cursor, search_scope_key,
    server_search_snapshot,
};

/// Shortest term the FTS5 trigram index can match; shorter terms use `LIKE`.
pub const MIN_FTS_CHARS: usize = 3;

/// A local search plus the list filters of `GET /api/messages` (§5.2).
///
/// `text` is the raw user query; [`search`] folds it. An empty `text` returns
/// the filtered list, which lets a caller use one code path whether or not the
/// user typed a search term.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilter {
    /// Raw user query; empty means "no text predicate".
    pub text: String,
    /// Restrict to one account.
    pub account_id: Option<String>,
    /// Restrict to one folder *path* (resolve a role name first with
    /// [`mail::resolve_folder_path`]).
    pub folder: Option<String>,
    /// Category ids, ANY semantics; empty means no category filter.
    pub category_ids: Vec<String>,
    /// Only unread messages.
    pub unread_only: bool,
    /// Requested page size; `None`/`0` uses [`cursor::DEFAULT_PAGE_LIMIT`].
    pub limit: Option<u32>,
    /// Opaque cursor from the previous page.
    pub cursor: Option<String>,
}

impl SearchFilter {
    /// Builds the search filter from the message-list filter the HTTP layer
    /// already parses; the `search` field becomes [`SearchFilter::text`].
    #[must_use]
    pub fn from_message_filter(filter: &MessageFilter) -> Self {
        Self {
            text: filter.search.clone().unwrap_or_default(),
            account_id: filter.account_id.clone(),
            folder: filter.folder.clone(),
            category_ids: filter.category_ids.clone(),
            unread_only: filter.unread_only,
            limit: filter.limit,
            cursor: filter.cursor.clone(),
        }
    }
}

/// One page of local search results, in the frozen `(sentAt DESC, id DESC)`
/// order.
///
/// An empty or short query still filters; an undecodable cursor is treated as
/// the first page (never an error, §1.5). An unknown folder simply matches no
/// rows.
///
/// # Errors
///
/// Returns [`crate::db::StoreError::Sqlite`] when the page cannot be read.
pub fn search(conn: &Connection, filter: &SearchFilter) -> Result<MessagePage> {
    let limit = cursor::page_limit(filter.limit);
    let limit_rows = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut conditions: Vec<String> = Vec::new();
    let mut values: Vec<SqlValue> = Vec::new();

    if let Some(account_id) = &filter.account_id {
        conditions.push("m.account_id = ?".to_owned());
        values.push(SqlValue::Text(account_id.clone()));
    }
    if let Some(folder) = filter
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let predicate = if folder == "INBOX" {
            "(f.path = ? OR m.folder_id IS NULL)"
        } else {
            "f.path = ?"
        };
        conditions.push(predicate.to_owned());
        values.push(SqlValue::Text(folder.to_owned()));
    }
    if filter.unread_only {
        conditions.push("m.is_read = 0".to_owned());
    }

    let text = normalize::normalize(filter.text.trim());
    if let Some((predicate, arguments)) = literal_predicate(&text) {
        conditions.push(predicate.to_owned());
        values.extend(arguments.into_iter().map(SqlValue::Text));
    }

    let mut category_ids: Vec<&str> = filter
        .category_ids
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect();
    category_ids.sort_unstable();
    category_ids.dedup();
    if !category_ids.is_empty() {
        let placeholders = vec!["?"; category_ids.len()].join(",");
        conditions.push(format!(
            "m.id IN (SELECT message_id FROM mail_categories WHERE category_id IN ({placeholders}))"
        ));
        for category_id in category_ids {
            values.push(SqlValue::Text(category_id.to_owned()));
        }
    }

    if let Some(keyset) = filter
        .cursor
        .as_deref()
        .and_then(cursor::decode)
        .filter(|keyset| mc_shared::time::parse_instant(&keyset.sent_at).is_ok())
    {
        // UTC stamps may have no fraction or different numbers of digits.
        // Remove equivalent trailing zeros before comparing chronological keys.
        conditions.push(
            "(page_stamp, m.id) < (substr(?, 1, 19) || rtrim(substr(?, 20), '.0Z'), ?)".to_owned(),
        );
        values.push(SqlValue::Text(keyset.sent_at.clone()));
        values.push(SqlValue::Text(keyset.sent_at));
        values.push(SqlValue::Text(keyset.id));
    }

    let mut sql = String::from(
        "SELECT m.id, m.account_id, COALESCE(f.path, 'INBOX') AS folder_path, m.from_name,
                m.from_email, m.subject, m.snippet, m.body_text, m.sent_at, m.is_read,
                m.has_attachments, m.is_junk,
                substr(m.sent_at, 1, 19) || rtrim(substr(m.sent_at, 20), '.0Z') AS page_stamp, m.remote_key
           FROM messages m
           LEFT JOIN folders f ON f.id = m.folder_id",
    );
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(" ORDER BY page_stamp DESC, m.id DESC LIMIT ?");
    values.push(SqlValue::Integer(i64::from(limit) + 1));

    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut items: Vec<MessageListItem> = Vec::new();
    while let Some(row) = rows.next()? {
        let stored_snippet: Option<String> = row.get(6)?;
        let body_text: String = row.get(7)?;
        items.push(MessageListItem {
            source: row
                .get::<_, String>("remote_key")?
                .starts_with(crate::repos::eml::PREFIX)
                .then_some(mc_shared::api::MessageSource::LocalEml),
            id: row.get(0)?,
            account_id: row.get(1)?,
            folder: row.get(2)?,
            from_name: row.get(3)?,
            from_email: row.get(4)?,
            subject: row.get(5)?,
            snippet: stored_snippet.unwrap_or_else(|| mail::snippet(&body_text)),
            sent_at: row.get(8)?,
            is_read: row.get(9)?,
            is_starred: None,
            has_attachments: row.get(10)?,
            is_junk: Some(row.get(11)?),
            category_ids: Vec::new(),
        });
    }

    let has_more = items.len() > limit_rows;
    if has_more {
        items.truncate(limit_rows);
    }
    let next_cursor = if has_more {
        items
            .last()
            .map(|item| cursor::encode(&item.sent_at, &item.id))
    } else {
        None
    };

    let ids: Vec<String> = items.iter().map(|item| item.id.clone()).collect();
    let mut categories = category_ids_for(conn, &ids)?;
    for item in &mut items {
        item.category_ids = categories.remove(&item.id).unwrap_or_default();
    }

    Ok(MessagePage { items, next_cursor })
}

fn literal_predicate(text: &str) -> Option<(&'static str, Vec<String>)> {
    if text.is_empty() {
        return None;
    }
    if text.chars().count() >= MIN_FTS_CHARS {
        return Some((
            "m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?)",
            vec![format!(
                "{{subject from_name from_email body_text}}: {}",
                fts_phrase(text)
            )],
        ));
    }
    Some((
        "(m.subject LIKE ? ESCAPE '\\' OR COALESCE(m.from_name, '') LIKE ? ESCAPE '\\'
           OR m.from_email LIKE ? ESCAPE '\\' OR m.body_text LIKE ? ESCAPE '\\')",
        vec![contains_like(text); 4],
    ))
}

/// Wraps the folded query in one FTS5 phrase.
///
/// A quoted string neutralises every operator and a doubled `"` is FTS5's
/// escape; NUL is dropped because FTS5 would read it as the end of the query.
fn fts_phrase(text: &str) -> String {
    let mut phrase = String::with_capacity(text.len() + 2);
    phrase.push('"');
    for character in text.chars() {
        match character {
            '"' => phrase.push_str("\"\""),
            '\0' => {}
            _ => phrase.push(character),
        }
    }
    phrase.push('"');
    phrase
}

/// Escapes `\`, `%` and `_` so a user term matches literally (the reference
/// implementation's `escapeLike`, `packages/core/src/store/like.ts`).
#[must_use]
pub fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Binds a `%contains%` pattern for a column compared with
/// `LIKE ? ESCAPE '\'` (the reference implementation's `containsLike`).
#[must_use]
pub fn contains_like(value: &str) -> String {
    format!("%{}%", escape_like(value))
}

/// Reads the category ids of a page of messages, ordered by category id.
fn category_ids_for(
    conn: &Connection,
    message_ids: &[String],
) -> Result<BTreeMap<String, Vec<String>>> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if message_ids.is_empty() {
        return Ok(grouped);
    }
    let placeholders = vec!["?"; message_ids.len()].join(",");
    let sql = format!(
        "SELECT message_id, category_id FROM mail_categories
          WHERE message_id IN ({placeholders})
          ORDER BY message_id ASC, category_id ASC"
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(message_ids.iter()))?;
    while let Some(row) = rows.next()? {
        let message_id: String = row.get(0)?;
        let category_id: String = row.get(1)?;
        grouped.entry(message_id).or_default().push(category_id);
    }
    Ok(grouped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use rusqlite::params;

    use crate::db::Db;
    use crate::repos::mail::{self, NewMessage};

    const ACCOUNT: &str = "acc-1";
    const OTHER_ACCOUNT: &str = "acc-2";
    const INBOX: &str = "fld-inbox";
    const ARCHIVE: &str = "fld-archive";
    const NOW: &str = "2026-11-12T00:00:00.000Z";

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn seed_account(db: &Db, id: &str, email: &str) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                 VALUES (?1, 'imap', 'work', ?2, '{}', ?3, ?3)",
                params![id, email, NOW],
            )?;
            Ok(())
        })
        .expect("seed account");
    }

    fn seed_folder(db: &Db, id: &str, account_id: &str, path: &str, role: &str) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO folders
                     (id, account_id, path, name, role, unread_count, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, 0, ?5, ?5)",
                params![id, account_id, path, role, NOW],
            )?;
            Ok(())
        })
        .expect("seed folder");
    }

    #[allow(clippy::too_many_arguments)]
    fn message(
        id: &str,
        account_id: &str,
        folder_id: &str,
        subject: &str,
        from_name: Option<&str>,
        from_email: &str,
        body: &str,
        sent_at: &str,
        is_read: bool,
    ) -> NewMessage {
        NewMessage {
            id: id.to_owned(),
            account_id: account_id.to_owned(),
            folder_id: Some(folder_id.to_owned()),
            thread_id: None,
            remote_key: format!("imap:{folder_id}:7:{id}"),
            uid: Some(id.to_owned()),
            uid_validity: Some(7),
            pop3_uidl: None,
            provider_ref: None,
            message_id: format!("<{id}@example.com>"),
            in_reply_to: None,
            references: Vec::new(),
            from_name: from_name.map(str::to_owned),
            from_email: from_email.to_owned(),
            to: vec!["me@example.com".to_owned()],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: subject.to_owned(),
            snippet: None,
            body_text: body.to_owned(),
            body_html: None,
            keywords: Vec::new(),
            has_attachments: false,
            is_read,
            is_starred: false,
            is_junk: false,
            is_draft: false,
            is_answered: false,
            is_forwarded: false,
            size_bytes: Some(42),
            headers: BTreeMap::new(),
            sent_at: sent_at.to_owned(),
            received_at: None,
        }
    }

    fn insert(db: &Db, message: &NewMessage) {
        db.transaction(|tx| mail::upsert(tx, message))
            .expect("upsert message");
    }

    fn query(text: &str) -> SearchFilter {
        SearchFilter {
            text: text.to_owned(),
            ..SearchFilter::default()
        }
    }

    fn run(db: &Db, filter: &SearchFilter) -> MessagePage {
        db.read(|conn| search(conn, filter)).expect("search")
    }

    fn seed_category(db: &Db, category_id: &str, message_id: &str) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO categories (id, name, created_at, updated_at)
                 VALUES (?1, ?1, ?2, ?2)",
                params![category_id, NOW],
            )?;
            tx.execute(
                "INSERT INTO mail_categories (message_id, category_id, created_at)
                 VALUES (?1, ?2, ?3)",
                params![message_id, category_id, NOW],
            )?;
            Ok(())
        })
        .expect("seed category");
    }

    fn seed_mailbox(db: &Db) {
        seed_account(db, ACCOUNT, "me@example.com");
        seed_account(db, OTHER_ACCOUNT, "other@example.com");
        seed_folder(db, INBOX, ACCOUNT, "INBOX", "inbox");
        seed_folder(db, ARCHIVE, ACCOUNT, "Archive", "archive");
    }

    #[test]
    fn finds_english_case_insensitively_in_subject_sender_and_body() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "Quarterly Report",
                Some("Alice Smith"),
                "alice@example.com",
                "The budget is ready",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );
        insert(
            &db,
            &message(
                "m2",
                ACCOUNT,
                INBOX,
                "Lunch",
                Some("Bob"),
                "bob@example.com",
                "Invoice attached",
                "2026-11-12T02:00:00.000Z",
                false,
            ),
        );

        assert_eq!(run(&db, &query("quarterly")).items.len(), 1);
        assert_eq!(run(&db, &query("QUARTERLY")).items.len(), 1);
        assert_eq!(run(&db, &query("alice")).items[0].id, "m1");
        assert_eq!(run(&db, &query("alice@example.com")).items[0].id, "m1");
        assert_eq!(run(&db, &query("invoice")).items[0].id, "m2");
        assert!(run(&db, &query("missing term")).items.is_empty());
    }

    #[test]
    fn finds_chinese_substrings_through_the_trigram_index_and_like_fallback() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "项目进度",
                Some("张伟"),
                "zhang@example.com",
                "请在本周五前提交项目计划书",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );

        // Four characters: the trigram index matches the substring.
        assert_eq!(run(&db, &query("项目计划")).items.len(), 1);
        // Two characters: FTS5 cannot tokenise them, so the LIKE fallback runs.
        assert_eq!(run(&db, &query("项目")).items.len(), 1);
        assert_eq!(run(&db, &query("计划")).items.len(), 1);
        assert!(run(&db, &query("发票")).items.is_empty());
    }

    #[test]
    fn folds_fullwidth_and_case_before_matching() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "Full Width Search",
                None,
                "sender@example.com",
                "nothing",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );

        assert_eq!(run(&db, &query("ｆｕｌｌ ｗｉｄｔｈ")).items.len(), 1);
        assert_eq!(run(&db, &query("ＦＵＬＬ")).items.len(), 1);
        assert_eq!(run(&db, &query("search")).items.len(), 1);
    }

    #[test]
    fn sql_and_fts_wildcards_are_literal() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "Progress",
                None,
                "sender@example.com",
                "100% done",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );
        insert(
            &db,
            &message(
                "m2",
                ACCOUNT,
                INBOX,
                "Underscore",
                None,
                "sender@example.com",
                "a_c",
                "2026-11-12T02:00:00.000Z",
                false,
            ),
        );

        assert_eq!(run(&db, &query("100%")).items[0].id, "m1");
        assert_eq!(run(&db, &query("a_c")).items[0].id, "m2");
        assert!(run(&db, &query("a%c")).items.is_empty());
        // One-character terms take the LIKE fallback; the wildcard is literal.
        assert_eq!(run(&db, &query("%")).items.len(), 1);
    }

    #[test]
    fn short_english_terms_use_the_like_fallback() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "Report",
                None,
                "sender@example.com",
                "body",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );

        assert_eq!(run(&db, &query("re")).items.len(), 1, "two-char term");
        assert_eq!(run(&db, &query("EP")).items.len(), 1, "case-insensitive");
        assert!(run(&db, &query("xy")).items.is_empty());
    }

    #[test]
    fn fts_operators_are_literal() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "Ticket foo:bar",
                None,
                "sender@example.com",
                "the \"quoted\" part",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );

        assert_eq!(run(&db, &query("foo:bar")).items.len(), 1);
        assert!(run(&db, &query("foo*")).items.is_empty());
        assert_eq!(run(&db, &query("\"quoted\"")).items.len(), 1);
    }

    #[test]
    fn like_patterns_escape_wildcards() {
        assert_eq!(escape_like("50%_off\\"), "50\\%\\_off\\\\");
        assert_eq!(contains_like("a%b"), "%a\\%b%");
    }

    #[test]
    fn combines_account_folder_category_and_unread_filters() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "Invoice one",
                None,
                "sender@example.com",
                "invoice body",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );
        insert(
            &db,
            &message(
                "m2",
                ACCOUNT,
                ARCHIVE,
                "Invoice two",
                None,
                "sender@example.com",
                "invoice body",
                "2026-11-12T02:00:00.000Z",
                false,
            ),
        );
        insert(
            &db,
            &message(
                "m3",
                OTHER_ACCOUNT,
                INBOX,
                "Invoice three",
                None,
                "sender@example.com",
                "invoice body",
                "2026-11-12T03:00:00.000Z",
                true,
            ),
        );
        seed_category(&db, "cat-billing", "m1");
        seed_category(&db, "cat-archive", "m2");

        let mut filter = query("invoice");
        filter.account_id = Some(ACCOUNT.to_owned());
        assert_eq!(run(&db, &filter).items.len(), 2);

        filter.folder = Some("Archive".to_owned());
        assert_eq!(run(&db, &filter).items[0].id, "m2");

        let mut filter = query("invoice");
        filter.category_ids = vec!["cat-archive".to_owned(), "cat-billing".to_owned()];
        assert_eq!(run(&db, &filter).items.len(), 2);

        let mut filter = query("invoice");
        filter.unread_only = true;
        let page = run(&db, &filter);
        assert_eq!(page.items.len(), 2);
        assert!(page.items.iter().all(|item| !item.is_read));

        let mut filter = query("invoice");
        filter.account_id = Some("missing-account".to_owned());
        assert!(run(&db, &filter).items.is_empty());
    }

    #[test]
    fn reports_assigned_categories_and_derived_snippets() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "Categorized",
                None,
                "sender@example.com",
                "  body \n\t text  ",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );
        seed_category(&db, "cat-b", "m1");
        seed_category(&db, "cat-a", "m1");

        let page = run(&db, &query("categorized"));
        assert_eq!(page.items[0].category_ids, vec!["cat-a", "cat-b"]);
        assert_eq!(page.items[0].snippet, "body text");
    }

    #[test]
    fn pages_without_duplicates_or_gaps() {
        let db = store();
        seed_mailbox(&db);
        for (id, hour) in [("m1", 1), ("m2", 2), ("m3", 3), ("m4", 4), ("m5", 5)] {
            insert(
                &db,
                &message(
                    id,
                    ACCOUNT,
                    INBOX,
                    "Paged",
                    None,
                    "sender@example.com",
                    "paged body",
                    &format!("2026-11-12T0{hour}:00:00.000Z"),
                    false,
                ),
            );
        }

        let mut filter = query("paged");
        filter.limit = Some(2);
        let first = run(&db, &filter);
        assert_eq!(
            first
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["m5", "m4"]
        );
        let cursor = first.next_cursor.expect("more pages");

        filter.cursor = Some(cursor);
        let second = run(&db, &filter);
        assert_eq!(
            second
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["m3", "m2"]
        );
        let cursor = second.next_cursor.expect("more pages");

        filter.cursor = Some(cursor);
        let third = run(&db, &filter);
        assert_eq!(
            third
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["m1"]
        );
        assert_eq!(third.next_cursor, None);
    }

    #[test]
    fn a_concurrent_insert_does_not_shift_later_pages() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "Paged",
                None,
                "sender@example.com",
                "paged body",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );
        insert(
            &db,
            &message(
                "m2",
                ACCOUNT,
                INBOX,
                "Paged",
                None,
                "sender@example.com",
                "paged body",
                "2026-11-12T02:00:00.000Z",
                false,
            ),
        );

        let mut filter = query("paged");
        filter.limit = Some(1);
        let first = run(&db, &filter);
        assert_eq!(first.items[0].id, "m2");

        // A newer message arrives between page requests: it belongs to the
        // head of page one only, never to this continuation.
        insert(
            &db,
            &message(
                "m3",
                ACCOUNT,
                INBOX,
                "Paged",
                None,
                "sender@example.com",
                "paged body",
                "2026-11-12T03:00:00.000Z",
                false,
            ),
        );

        filter.cursor = first.next_cursor;
        let second = run(&db, &filter);
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].id, "m1");
    }

    #[test]
    fn ties_on_the_send_stamp_break_by_id_descending() {
        let db = store();
        seed_mailbox(&db);
        for id in ["aaa", "bbb"] {
            insert(
                &db,
                &message(
                    id,
                    ACCOUNT,
                    INBOX,
                    "Tie",
                    None,
                    "sender@example.com",
                    "tie body",
                    "2026-11-12T01:00:00.000Z",
                    false,
                ),
            );
        }

        let page = run(&db, &query("tie"));
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["bbb", "aaa"]
        );
    }

    #[test]
    fn an_invalid_cursor_starts_from_the_first_page() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "One",
                None,
                "sender@example.com",
                "first",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );

        let mut filter = query("first");
        filter.cursor = Some("not a cursor".to_owned());
        let page = run(&db, &filter);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_cursor, None);
    }

    #[test]
    fn an_empty_query_returns_the_filtered_list() {
        let db = store();
        seed_mailbox(&db);
        insert(
            &db,
            &message(
                "m1",
                ACCOUNT,
                INBOX,
                "One",
                None,
                "sender@example.com",
                "first",
                "2026-11-12T01:00:00.000Z",
                false,
            ),
        );
        insert(
            &db,
            &message(
                "m2",
                ACCOUNT,
                ARCHIVE,
                "Two",
                None,
                "sender@example.com",
                "second",
                "2026-11-12T02:00:00.000Z",
                false,
            ),
        );

        let mut filter = SearchFilter::default();
        assert_eq!(run(&db, &filter).items.len(), 2);
        filter.folder = Some("Archive".to_owned());
        assert_eq!(run(&db, &filter).items[0].id, "m2");
    }

    #[test]
    fn a_stale_index_row_never_surfaces_a_deleted_message() {
        let db = store();
        seed_mailbox(&db);
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO messages_fts (rowid, subject, from_name, from_email, recipients, body_text)
                 VALUES (999999, 'ghost', '', '', '', 'ghost body')",
                [],
            )?;
            Ok(())
        })
        .expect("seed stale index row");

        assert!(run(&db, &query("ghost")).items.is_empty());
    }

    #[test]
    fn the_message_filter_bridge_carries_every_field() {
        let filter = MessageFilter {
            account_id: Some(ACCOUNT.to_owned()),
            folder: Some("INBOX".to_owned()),
            category_ids: vec!["cat".to_owned()],
            search: Some("hello".to_owned()),
            unread_only: true,
            limit: Some(5),
            cursor: Some("cursor".to_owned()),
        };
        let bridged = SearchFilter::from_message_filter(&filter);
        assert_eq!(bridged.text, "hello");
        assert_eq!(bridged.account_id.as_deref(), Some(ACCOUNT));
        assert_eq!(bridged.folder.as_deref(), Some("INBOX"));
        assert_eq!(bridged.category_ids, vec!["cat"]);
        assert!(bridged.unread_only);
        assert_eq!(bridged.limit, Some(5));
        assert_eq!(bridged.cursor.as_deref(), Some("cursor"));
    }
}
