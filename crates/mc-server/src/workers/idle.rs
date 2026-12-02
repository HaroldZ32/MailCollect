//! Account sync supervision and IMAP IDLE wakeups.

mod status;
pub(crate) use status::SyncActivity;

use std::{collections::HashMap, sync::Arc, time::Duration};

use mc_mail::types::{MailProvider, WatchHandle};
use mc_shared::domain::Account;
use mc_store::repos::accounts;
use tokio::{
    sync::{Notify, mpsc, watch},
    task::{AbortHandle, JoinSet},
    time::{Instant, interval, sleep_until},
};

use super::sync::{self, Observation};
use crate::{routes::accounts::source_for_account, state::AppState};

const BASE_RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_secs(60);

pub(super) struct SyncCommand {
    pub account_id: String,
    pub full: bool,
}

struct Lane {
    account: Account,
    generation: u64,
    send: mpsc::UnboundedSender<bool>,
    cancel: watch::Sender<bool>,
    task: AbortHandle,
}

struct IdleWatch(Option<WatchHandle>);

impl IdleWatch {
    async fn stop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.stop_and_wait().await;
        }
    }
}

impl Drop for IdleWatch {
    fn drop(&mut self) {
        if let Some(handle) = self.0.as_mut() {
            handle.stop();
        }
    }
}

pub(super) async fn supervise(state: AppState, mut commands: mpsc::Receiver<SyncCommand>) {
    let mut shutdown = state.shutdown.subscribe();
    let mut reconcile = interval(Duration::from_secs(5));
    let mut lanes: HashMap<String, Lane> = HashMap::new();
    let mut pending = HashMap::new();
    let mut tasks = JoinSet::new();
    while !*shutdown.borrow() {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = reconcile.tick() => {},
            _ = state.sync_activity.changes.notified() => {},
            command = commands.recv() => {
                let Some(command) = command else { break; };
                pending.entry(command.account_id).and_modify(|full| *full |= command.full).or_insert(command.full);
            }
            result = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = result && error.is_panic() {
                    tracing::error!("account sync worker terminated unexpectedly");
                }
            }
        }
        // A lane must see the account commit and its first-poll policy together.
        let _lifecycle = state.services.lock_mail_lifecycle();
        let Ok(records) = state.db.read(accounts::list) else {
            tracing::warn!("could not read accounts for background sync");
            continue;
        };
        lanes.retain(|id, lane: &mut Lane| {
            if lane.task.is_finished() {
                return false;
            }
            let current = records.iter().find(|record| record.account.id == *id);
            if !current.is_some_and(|record| same_connection(&record.account, &lane.account))
                || state.sync_activity.generation(id) != lane.generation
            {
                lane.cancel.send_replace(true);
            }
            true
        });
        pending.retain(|id, _| records.iter().any(|record| record.account.id == *id));
        for record in records {
            let account = record.account;
            let id = &account.id;
            if let Some(lane) = lanes.get(id) {
                if !*lane.cancel.borrow()
                    && let Some(full) = pending.get(id)
                    && lane.send.send(*full).is_ok()
                {
                    pending.remove(id);
                }
                continue;
            }
            let first = pending.remove(id);
            if account.enabled || first.is_some() {
                lanes.insert(id.clone(), spawn(&state, &mut tasks, account, first));
            }
        }
    }
    for lane in lanes.values() {
        lane.cancel.send_replace(true);
    }
    while let Some(result) = tasks.join_next().await {
        if result.is_err() {
            tracing::debug!("account sync worker terminated during shutdown");
        }
    }
}

fn same_connection(current: &Account, prior: &Account) -> bool {
    current.enabled == prior.enabled
        && current.provider == prior.provider
        && current.email == prior.email
        && current.config == prior.config
}

fn spawn(state: &AppState, tasks: &mut JoinSet<()>, account: Account, first: Option<bool>) -> Lane {
    let (send, recv) = mpsc::unbounded_channel();
    let (cancel, cancellation) = watch::channel(false);
    let generation = state.sync_activity.generation(&account.id);
    let task = tasks.spawn(run_account(
        state.clone(),
        account.clone(),
        generation,
        recv,
        cancellation,
        first,
    ));
    Lane {
        account,
        generation,
        send,
        cancel,
        task,
    }
}

async fn run_account(
    state: AppState,
    account: Account,
    generation: u64,
    mut requests: mpsc::UnboundedReceiver<bool>,
    mut cancel: watch::Receiver<bool>,
    first: Option<bool>,
) {
    let mut wake = Arc::new(Notify::new());
    let mut lost = Arc::new(Notify::new());
    let mut watch = IdleWatch(None);
    let mut no_idle = false;
    let mut initialized = false;
    let mut delay = BASE_RETRY;
    let mut next = first;
    let mut deadline = state
        .sync_activity
        .first_poll(&account.id, generation)
        .unwrap_or_else(Instant::now);

    while !*cancel.borrow() {
        let full = match next.take() {
            Some(full) => full,
            None => tokio::select! {
                biased;
                _ = cancel.changed() => break,
                _ = lost.notified(), if watch.0.is_some() => {
                    watch.stop().await;
                    sync::unavailable(&state, &account.id, Some(Observation { generation, notify: false, retry: Some(delay) }));
                    deadline = Instant::now() + delay;
                    delay = (delay * 2).min(MAX_RETRY);
                    continue;
                }
                request = requests.recv() => match request { Some(full) => full, None => break },
                _ = sleep_until(deadline), if account.enabled => false,
                _ = wake.notified(), if watch.0.is_some() => false,
            },
        };
        let mut full = full;
        while let Ok(request) = requests.try_recv() {
            full |= request;
        }
        let observation = Observation {
            generation,
            notify: initialized && account.enabled && !full,
            retry: account.enabled.then_some(delay),
        };
        let source = source_for_account(&state, &account.id);
        let ok = match &source {
            Ok(source) => tokio::select! {
                biased;
                _ = cancel.changed() => break,
                ok = sync::receive(&state, source.as_ref(), &account.id, full, Some(observation)) => ok,
            },
            Err(_) => {
                sync::unavailable(&state, &account.id, Some(observation));
                false
            }
        };
        if !ok {
            watch.stop().await;
            no_idle = false;
            deadline = state
                .sync_activity
                .retry_deadline(&account.id, generation)
                .unwrap_or_else(|| Instant::now() + delay);
            delay = (delay * 2).min(MAX_RETRY);
            continue;
        }
        initialized = true;
        let Ok(source) = source else {
            break;
        };
        if account.enabled
            && !no_idle
            && watch.0.is_none()
            && source.provider() == MailProvider::Imap
        {
            wake = Arc::new(Notify::new());
            lost = Arc::new(Notify::new());
            let on_new = Arc::clone(&wake);
            let on_lost = Arc::clone(&lost);
            let handle = tokio::select! {
                biased;
                _ = cancel.changed() => break,
                handle = source.watch_supervised(Arc::new(move || on_new.notify_one()), Arc::new(move || on_lost.notify_one())) => handle,
            };
            match handle {
                Ok(handle) => {
                    no_idle = handle.is_none();
                    watch.0 = handle;
                }
                Err(_) => {
                    sync::unavailable(&state, &account.id, Some(observation));
                    deadline = Instant::now() + delay;
                    delay = (delay * 2).min(MAX_RETRY);
                    continue;
                }
            }
        } else {
            delay = BASE_RETRY;
        }
        deadline = Instant::now() + POLL;
    }
    watch.stop().await;
}
