//! Additional cross-account search and facets for §15.5.

use jiff::{Timestamp, civil::Date};
use std::collections::{BTreeMap, BTreeSet};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mc_shared::search::{DateFacet, FolderFacet, GlobalSearchResponse, PersonFacet, SearchFacets};
use rusqlite::{Connection, params_from_iter};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{category_ids_for, literal_predicate};
use crate::cursor;
use crate::db::{Result, StoreError};
use crate::normalize;
use crate::repos::mail;

/// Filter values that determine the complete result set and cursor scope.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SearchScope {
    pub text: String,
    pub account_id: Option<String>,
    pub folder_id: Option<String>,
    pub person: Option<String>,
    pub from_date: Option<Date>,
    pub to_date: Option<Date>,
    pub timezone: String,
}

impl SearchScope {
    fn normalized(mut self) -> Self {
        self.text = normalize::normalize(self.text.trim());
        self.person = self.person.as_deref().map(sender);
        self
    }

    fn matches_date(&self, day: Date) -> bool {
        self.from_date.is_none_or(|from| day >= from) && self.to_date.is_none_or(|to| day <= to)
    }

    fn fingerprint(&self) -> Result<String> {
        let body = serde_json::to_vec(self).map_err(|error| StoreError::Data(error.to_string()))?;
        let mut hash = Sha256::new();
        hash.update(b"global-search-v1:sent-at-desc:id-desc\0");
        hash.update(body);
        Ok(URL_SAFE_NO_PAD.encode(hash.finalize()))
    }
}

/// Complete search scope together with the requested page.
#[derive(Debug, Clone, Default)]
pub struct GlobalSearchFilter {
    pub scope: SearchScope,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Key {
    sent_at: Timestamp,
    id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Hit {
    key: Key,
    path: String,
}

#[derive(Serialize, Deserialize)]
struct Position {
    scope: String,
    key: Key,
}

impl Position {
    fn decode(encoded: &str, scope: &str) -> Option<Key> {
        if encoded.len() > 4096 {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        let position: Self = serde_json::from_slice(&bytes).ok()?;
        (position.scope == scope && !position.key.id.is_empty()).then_some(position.key)
    }

    fn encode(self) -> Result<String> {
        serde_json::to_vec(&self)
            .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
            .map_err(|error| StoreError::Data(error.to_string()))
    }
}

#[derive(Default)]
struct Counts {
    people: BTreeMap<String, u64>,
    folders: BTreeMap<(String, String, String), u64>,
    dates: BTreeMap<Date, u64>,
}

impl Counts {
    fn finish(self) -> SearchFacets {
        SearchFacets {
            people: self
                .people
                .into_iter()
                .map(|(email, count)| PersonFacet { email, count })
                .collect(),
            folders: self
                .folders
                .into_iter()
                .map(|((account_id, folder_id, path), count)| FolderFacet {
                    account_id,
                    folder_id,
                    path,
                    count,
                })
                .collect(),
            dates: self
                .dates
                .into_iter()
                .rev()
                .map(|(date, count)| DateFacet {
                    date: date.to_string(),
                    count,
                })
                .collect(),
        }
    }
}

/// Searches cached mail and counts facets before applying the query-scoped keyset.
///
/// Scans only match metadata and retains at most one page of item keys. The
/// reader transaction keeps page hydration and counts on one SQLite snapshot.
/// `local_day` must use the profile timezone named by the scope.
///
/// # Errors
///
/// Returns a store error for failed queries or a connection already in a transaction.
pub fn global_search(
    conn: &Connection,
    filter: GlobalSearchFilter,
    local_day: impl Fn(Timestamp) -> Date,
) -> Result<GlobalSearchResponse> {
    let scope = filter.scope.normalized();
    let scope_hash = scope.fingerprint()?;
    let after = filter
        .cursor
        .as_deref()
        .and_then(|encoded| Position::decode(encoded, &scope_hash));
    let limit = cursor::page_limit(filter.limit) as usize;
    search_page(conn, &scope, scope_hash, after, limit, None, local_day)
}

/// Compare native candidates with all local predicates and freeze the complete page.
pub fn server_search_snapshot(
    conn: &Connection,
    scope: SearchScope,
    ids: &BTreeSet<String>,
    local_day: impl Fn(Timestamp) -> Date,
) -> Result<GlobalSearchResponse> {
    let scope = scope.normalized();
    search_page(
        conn,
        &scope,
        scope.fingerprint()?,
        None,
        ids.len(),
        Some(ids),
        local_day,
    )
}

/// The normalized filters used by both cursor types.
pub fn search_scope_key(scope: &SearchScope) -> Result<String> {
    scope.clone().normalized().fingerprint()
}

/// Checks a local cursor before trusting a fallback continuation.
pub fn matches_local_cursor(scope: &SearchScope, cursor: &str) -> Result<bool> {
    Ok(Position::decode(cursor, &search_scope_key(scope)?).is_some())
}

fn search_page(
    conn: &Connection,
    scope: &SearchScope,
    scope_hash: String,
    after: Option<Key>,
    limit: usize,
    ids: Option<&BTreeSet<String>>,
    local_day: impl Fn(Timestamp) -> Date,
) -> Result<GlobalSearchResponse> {
    let tx = conn.unchecked_transaction()?;
    let (mut sql, mut values) = match_query(scope);
    if let Some(ids) = ids {
        sql.push_str(" AND m.id IN (SELECT value FROM json_each(?))");
        values
            .push(serde_json::to_string(ids).map_err(|error| StoreError::Data(error.to_string()))?);
    }
    let mut counts = Counts::default();
    let mut page = BTreeSet::new();
    {
        let mut statement = tx.prepare(&sql)?;
        let mut rows = statement.query(params_from_iter(values))?;
        while let Some(row) = rows.next()? {
            let stamp: String = row.get(1)?;
            let Ok(sent_at) = mc_shared::time::parse_instant(&stamp) else {
                continue;
            };
            let day = local_day(sent_at);
            if !scope.matches_date(day) {
                continue;
            }
            *counts.dates.entry(day).or_default() += 1;
            let person = sender(&row.get::<_, String>(2)?);
            if !person.is_empty() {
                *counts.people.entry(person).or_default() += 1;
            }
            let path: String = row.get(5)?;
            if let Some(id) = row.get::<_, Option<String>>(4)? {
                *counts
                    .folders
                    .entry((row.get(3)?, id, path.clone()))
                    .or_default() += 1;
            }
            let key = Key {
                sent_at,
                id: row.get(0)?,
            };
            if after.as_ref().is_none_or(|after| key < *after) {
                page.insert(Hit { key, path });
                if page.len() > limit + 1 {
                    page.pop_first();
                }
            }
        }
    }
    let has_more = page.len() > limit;
    let page: Vec<_> = page.into_iter().rev().take(limit).collect();
    let ids: Vec<_> = page.iter().map(|hit| hit.key.id.clone()).collect();
    let mut categories = category_ids_for(&tx, &ids)?;
    let mut items = Vec::with_capacity(page.len());
    for hit in &page {
        let id = &hit.key.id;
        let message = mail::get(&tx, id)?
            .ok_or_else(|| StoreError::Data("search snapshot lost a message".to_owned()))?;
        items.push(message.to_list_item(&hit.path, categories.remove(id).unwrap_or_default()));
    }
    tx.commit()?;
    let next_cursor = page
        .last()
        .filter(|_| has_more)
        .map(|hit| {
            Position {
                scope: scope_hash,
                key: hit.key.clone(),
            }
            .encode()
        })
        .transpose()?;
    Ok(GlobalSearchResponse {
        items,
        next_cursor,
        facets: counts.finish(),
        source: None,
        fallback: None,
    })
}

fn sender(text: &str) -> String {
    text.trim().to_ascii_lowercase()
}

fn match_query(scope: &SearchScope) -> (String, Vec<String>) {
    let mut sql = String::from(
        "SELECT m.id, m.sent_at, m.from_email, m.account_id, f.id, COALESCE(f.path, 'INBOX')
         FROM messages m LEFT JOIN folders f ON f.id = m.folder_id AND f.account_id = m.account_id
         WHERE (f.search_override = 1 OR (f.search_override IS NULL AND m.is_junk = 0
                AND COALESCE(f.role, 'none') NOT IN ('trash', 'junk')))",
    );
    let mut args = Vec::new();
    for (clause, val) in [
        (" AND m.account_id = ?", &scope.account_id),
        (" AND f.id = ?", &scope.folder_id),
        (" AND lower(trim(m.from_email)) = ?", &scope.person),
    ] {
        if let Some(val) = val {
            sql.push_str(clause);
            args.push(val.clone());
        }
    }
    if let Some((predicate, text_args)) = literal_predicate(&scope.text) {
        sql.push_str(" AND ");
        sql.push_str(predicate);
        args.extend(text_args);
    }
    (sql, args)
}
