use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use mc_shared::search::{GlobalSearchResponse, SearchSource};
use uuid::Uuid;

use crate::state::AppState;

use super::candidates::Plan;

const TTL: Duration = Duration::from_secs(120);
const CAPACITY: usize = 32;
const SLOT: &str = "search.server-snapshots";
static INIT: Mutex<()> = Mutex::new(());

#[derive(Default)]
pub(super) struct Snapshots(Mutex<VecDeque<Entry>>);

struct Entry {
    id: Uuid,
    scope: String,
    plan: Plan,
    expires: Instant,
    page: GlobalSearchResponse,
}

pub(super) fn for_state(state: &AppState) -> Arc<Snapshots> {
    let _guard = INIT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(cache) = state.services.service(SLOT) {
        return cache;
    }
    let cache = Arc::new(Snapshots::default());
    state.services.install(SLOT, Arc::clone(&cache));
    cache
}

impl Snapshots {
    pub(super) fn page(
        &self,
        scope: &str,
        plan: &Plan,
        cursor: &str,
        limit: usize,
    ) -> Option<GlobalSearchResponse> {
        let (id, offset) = cursor.strip_prefix("m3-server:")?.split_once(':')?;
        let id = Uuid::parse_str(id).ok()?;
        let offset = offset.parse::<usize>().ok()?;
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        entries.retain(|entry| entry.expires > now);
        let entry = entries
            .iter()
            .find(|entry| entry.id == id && entry.scope == scope && &entry.plan == plan)?;
        (offset > 0 && offset < entry.page.items.len()).then(|| entry.slice(offset, limit))
    }

    pub(super) fn insert(
        &self,
        scope: String,
        plan: Plan,
        page: GlobalSearchResponse,
        limit: usize,
    ) -> GlobalSearchResponse {
        let entry = Entry {
            id: Uuid::new_v4(),
            scope,
            plan,
            expires: Instant::now() + TTL,
            page,
        };
        let result = entry.slice(0, limit);
        if result.next_cursor.is_some() {
            let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            entries.retain(|entry| entry.expires > now);
            if entries.len() >= CAPACITY {
                entries.pop_front();
            }
            entries.push_back(entry);
        }
        result
    }
}

impl Entry {
    fn slice(&self, offset: usize, limit: usize) -> GlobalSearchResponse {
        let end = (offset + limit).min(self.page.items.len());
        GlobalSearchResponse {
            items: self.page.items[offset..end].to_vec(),
            next_cursor: (end < self.page.items.len())
                .then(|| format!("m3-server:{}:{end}", self.id)),
            facets: self.page.facets.clone(),
            source: Some(SearchSource::Server),
            fallback: Some(None),
        }
    }
}
