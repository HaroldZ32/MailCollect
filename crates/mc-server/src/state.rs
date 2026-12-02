//! Shared state handed to every route handler and background worker.
//!
//! The state carries the four things a request needs and nothing else: the
//! store, the process-wide event bus, the per-launch API token, and the service
//! handles whose crates land after the server core. Missing services resolve to
//! `None` instead of failing the whole server, so a lane can install its handle
//! (LLM port, rules engine, per-account mail adapter) without editing this file.
//!
//! This module is the DI seam consumed by lanes that land after the server core
//! (SSE, route families, workers). Those consumers live in other contract
//! scopes, so until they exist `dead_code` would fire on every staged handle;
//! the allow is removed once the last consumer is wired.
#![allow(dead_code)]

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use mc_mail::graph::GraphSource;
use mc_mail::types::MailSource;
use mc_shared::events::ServerEvent;
use mc_store::db::Db;
use tokio::sync::broadcast;

use crate::auth::ApiToken;

/// How many recent events the SSE endpoint may replay after a reconnect.
const EVENT_HISTORY: usize = 1024;

/// Live backlog per subscriber; a slow SSE client is dropped, never
/// back-pressured (the replay window still lets it recover by id).
const EVENT_BACKLOG: usize = 256;

/// Slot name of the LLM port; installed by the LLM lane once `mc-llm` lands.
pub const LLM_SLOT: &str = "llm";

/// Slot name of the rules engine; installed by the rules lane.
pub const RULES_SLOT: &str = "rules";

/// One sequenced server event; [`EventEnvelope::id`] is the SSE `id:` value and
/// what a reconnecting client sends back as `Last-Event-ID`.
#[derive(Debug, Clone)]
pub struct EventEnvelope {
    id: u64,
    event: ServerEvent,
}

impl EventEnvelope {
    /// Monotonic 1-based event id.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The frozen event payload; `ServerEvent::event_name` gives the SSE name.
    #[must_use]
    pub fn event(&self) -> &ServerEvent {
        &self.event
    }
}

struct EventBusInner {
    epoch: uuid::Uuid,
    history: Mutex<VecDeque<Arc<EventEnvelope>>>,
    sender: broadcast::Sender<Arc<EventEnvelope>>,
}

/// Process-wide event bus: the SSE endpoint and every worker share one instance.
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}

impl EventBus {
    /// Creates an empty bus.
    pub fn new() -> Self {
        let (sender, _receiver) = broadcast::channel(EVENT_BACKLOG);
        Self {
            inner: Arc::new(EventBusInner {
                epoch: uuid::Uuid::new_v4(),
                history: Mutex::new(VecDeque::new()),
                sender,
            }),
        }
    }

    /// Assigns the next id, records the event for replay and fans it out.
    ///
    /// Returns the id; publishing does not wait for subscribers.
    pub fn publish(&self, event: ServerEvent) -> u64 {
        let mut history = self
            .inner
            .history
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let head = history.back().map_or(0, |event| event.id);
        if matches!(event, ServerEvent::Ready(_) | ServerEvent::Resync(_)) {
            return head;
        }
        let id = head + 1;
        let envelope = Arc::new(EventEnvelope { id, event });
        history.push_back(Arc::clone(&envelope));
        if history.len() > EVENT_HISTORY {
            history.pop_front();
        }
        if self.inner.sender.send(envelope).is_err() {
            tracing::trace!(id, "event retained for replay without live subscribers");
        }
        id
    }

    /// Subscribes to events published after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<EventEnvelope>> {
        self.inner.sender.subscribe()
    }

    /// Events with an id greater than `last_id`, oldest first, for reconnects.
    pub fn replay_since(&self, last_id: u64) -> Vec<Arc<EventEnvelope>> {
        let history = self
            .inner
            .history
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        history
            .iter()
            .filter(|envelope| envelope.id > last_id)
            .cloned()
            .collect()
    }

    /// The event epoch changes on every process launch.
    pub fn epoch(&self) -> uuid::Uuid {
        self.inner.epoch
    }

    /// Highest id handed out so far (`0` before the first publish).
    pub fn latest_id(&self) -> u64 {
        self.inner
            .history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .back()
            .map_or(0, |event| event.id)
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

/// Long-lived service handles shared across handlers and workers.
///
/// The mail registry is typed (`Arc<dyn MailSource>`) because `mc-mail` already
/// freezes that port. Services whose crates land later are kept in type-erased
/// slots: the owning lane installs its handle under [`LLM_SLOT`] / [`RULES_SLOT`]
/// at startup and consumers resolve it with [`Services::service`]. An absent
/// service is `None`, which is how the base routes keep working before those
/// lanes land.
#[derive(Clone, Default)]
pub struct Services {
    mail: Arc<RwLock<HashMap<String, RegisteredMailSource>>>,
    mail_lifecycle: Arc<Mutex<()>>,
    folder_operations: Arc<Mutex<FolderLocks>>,
    slots: Arc<RwLock<HashMap<&'static str, Arc<dyn Any + Send + Sync>>>>,
}

type FolderLocks = HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>;

#[derive(Clone)]
enum RegisteredMailSource {
    Adapter(Arc<dyn MailSource>),
    Graph(Arc<GraphSource>),
}

impl RegisteredMailSource {
    fn into_source(self) -> Arc<dyn MailSource> {
        match self {
            Self::Adapter(source) => source,
            Self::Graph(source) => source,
        }
    }
}

impl Services {
    /// Registers (or replaces) the adapter serving `account_id`.
    pub fn install_mail_source(
        &self,
        account_id: impl Into<String>,
        source: Arc<dyn MailSource>,
    ) -> Option<Arc<dyn MailSource>> {
        self.mail
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(account_id.into(), RegisteredMailSource::Adapter(source))
            .map(RegisteredMailSource::into_source)
    }

    /// Serializes one account's mailbox lifecycle against its background sync.
    pub(crate) async fn lock_folders(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut operations = self
                .folder_operations
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            operations.retain(|_, lock| lock.strong_count() != 0);
            if let Some(lock) = operations.get(id).and_then(std::sync::Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                operations.insert(id.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }

    /// Serializes account changes with building or reusing an adapter.
    pub(crate) fn lock_mail_lifecycle(&self) -> MutexGuard<'_, ()> {
        self.mail_lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn install_graph_source(&self, account_id: String, source: Arc<GraphSource>) {
        self.mail
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(account_id, RegisteredMailSource::Graph(source));
    }

    pub(crate) fn graph_source(&self, account_id: &str) -> Option<Arc<GraphSource>> {
        let mail = self.mail.read().unwrap_or_else(PoisonError::into_inner);
        match mail.get(account_id)? {
            RegisteredMailSource::Graph(source) => Some(Arc::clone(source)),
            RegisteredMailSource::Adapter(_) => None,
        }
    }

    /// The adapter registered for `account_id`, if the account is connected.
    #[must_use]
    pub fn mail_source(&self, account_id: &str) -> Option<Arc<dyn MailSource>> {
        self.mail
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(account_id)
            .cloned()
            .map(RegisteredMailSource::into_source)
    }

    /// Forgets the adapter for an account (logout or account deletion).
    pub fn remove_mail_source(&self, account_id: &str) -> Option<Arc<dyn MailSource>> {
        self.mail
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(account_id)
            .map(RegisteredMailSource::into_source)
    }

    /// Whether an adapter is registered for `account_id`.
    #[must_use]
    pub fn has_mail_source(&self, account_id: &str) -> bool {
        self.mail
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(account_id)
    }

    /// Installs a typed service under one of the `*_SLOT` names.
    pub fn install<T: Any + Send + Sync>(
        &self,
        slot: &'static str,
        service: Arc<T>,
    ) -> Option<Arc<dyn Any + Send + Sync>> {
        self.slots
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(slot, service)
    }

    /// Resolves the service installed under `slot`; `None` until it lands or
    /// when the installed handle has a different type.
    #[must_use]
    pub fn service<T: Any + Send + Sync>(&self, slot: &'static str) -> Option<Arc<T>> {
        let slots = self.slots.read().unwrap_or_else(PoisonError::into_inner);
        let service = slots.get(slot)?;
        Arc::clone(service).downcast::<T>().ok()
    }
}

/// Process-wide server state.
#[derive(Clone)]
pub struct AppState {
    /// Root of the on-disk data directory (database, blobs, keys).
    pub data_dir: PathBuf,
    /// The one SQLite handle the server process owns (C1).
    pub db: Db,
    /// Events fanned out to `GET /api/events`.
    pub events: EventBus,
    /// Bearer token of this launch.
    pub token: ApiToken,
    /// Mail adapters and the not-yet-landed service slots.
    pub services: Services,
    /// Process shutdown signal shared by workers and open SSE connections.
    pub shutdown: tokio::sync::watch::Sender<bool>,
    /// Keeps outbox transition events in commit order.
    pub outbox_transition: Arc<Mutex<()>>,
    /// Wakes the delivery worker when a queued row becomes due.
    pub outbox_ready: Arc<tokio::sync::Notify>,
    /// Coalesces triggers while an extraction batch is processing.
    pub extract_ready: Arc<tokio::sync::Notify>,
    /// Per-account background receive state and configuration invalidation.
    pub sync_activity: Arc<crate::workers::idle::SyncActivity>,
    pub junk_ready: Arc<tokio::sync::Notify>,
    pub(crate) junk_notices: Arc<crate::workers::junk::PendingNotices>,
    pub(crate) print: Arc<crate::routes::print::PrintService>,
}

impl AppState {
    /// Creates state for a running server; the bus and services start empty.
    pub fn new(data_dir: PathBuf, db: Db, token: ApiToken) -> Self {
        Self {
            data_dir,
            db,
            events: EventBus::new(),
            token,
            services: Services::default(),
            shutdown: tokio::sync::watch::channel(false).0,
            outbox_transition: Arc::new(Mutex::new(())),
            outbox_ready: Arc::new(tokio::sync::Notify::new()),
            extract_ready: Arc::new(tokio::sync::Notify::new()),
            sync_activity: Arc::default(),
            junk_ready: Arc::new(tokio::sync::Notify::new()),
            junk_notices: Arc::default(),
            print: Arc::default(),
        }
    }

    /// Reuses a pre-built event bus (main wires workers onto the same one).
    #[must_use]
    pub fn with_events(mut self, events: EventBus) -> Self {
        self.events = events;
        self
    }

    /// Reuses pre-built service handles.
    #[must_use]
    pub fn with_services(mut self, services: Services) -> Self {
        self.services = services;
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mc_shared::events::{ErrorEventData, ServerEvent};

    use super::{AppState, EventBus, LLM_SLOT, Services};

    fn event() -> ServerEvent {
        ServerEvent::Error(ErrorEventData {
            message: "test event".into(),
        })
    }

    #[test]
    fn event_ids_are_monotonic_and_replayable() {
        let bus = EventBus::new();
        let first = bus.publish(event());
        let second = bus.publish(event());

        assert_eq!((first, second), (1, 2));
        assert_eq!(bus.latest_id(), 2);

        let replay = bus.replay_since(first);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].id(), second);
        assert_eq!(bus.replay_since(0).len(), 2);
    }

    #[test]
    fn subscribers_receive_published_events() {
        let bus = EventBus::new();
        let mut receiver = bus.subscribe();
        let id = bus.publish(event());

        let received = receiver.try_recv().expect("event delivered");
        assert_eq!(received.id(), id);
        assert_eq!(received.event().event_name(), "error");
    }

    #[test]
    fn service_slots_round_trip_typed_handles() {
        struct Marker(u8);

        let services = Services::default();
        assert!(services.service::<Marker>(LLM_SLOT).is_none());

        services.install(LLM_SLOT, Arc::new(Marker(7)));
        assert_eq!(
            services.service::<Marker>(LLM_SLOT).expect("installed").0,
            7
        );
        assert!(
            services.service::<u8>(LLM_SLOT).is_none(),
            "a wrong type must not downcast"
        );
    }

    #[test]
    fn state_is_cloneable_because_handlers_share_one_handle() {
        let db = mc_store::db::Db::open_in_memory().expect("store");
        let token = crate::auth::ApiToken::new("state-test");
        let state = AppState::new(std::path::PathBuf::from("/tmp/mc-state"), db, token);
        let clone = state.clone();
        assert_eq!(clone.data_dir, state.data_dir);
        assert_eq!(clone.events.latest_id(), 0);
    }
}
