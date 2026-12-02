use std::{
    collections::HashMap,
    sync::{PoisonError, RwLock},
    time::Duration,
};

use jiff::Timestamp;
use mc_shared::api::{AccountSyncState, AccountView};
use tokio::{sync::Notify, time::Instant};

#[derive(Default)]
pub(crate) struct SyncActivity {
    accounts: RwLock<HashMap<String, Activity>>,
    pub(super) changes: Notify,
}

#[derive(Default)]
struct Activity {
    generation: u64,
    phase: Option<AccountSyncState>,
    retry_at: Option<String>,
    retry_deadline: Option<Instant>,
    first_poll: Option<Instant>,
}

impl SyncActivity {
    pub(crate) fn update_view(&self, view: &mut AccountView) {
        if !view.enabled {
            view.sync_state = Some(AccountSyncState::Stopped);
            view.retry_at = None;
            return;
        }
        let snapshots = self.accounts.read().unwrap_or_else(PoisonError::into_inner);
        let snapshot = snapshots.get(&view.id);
        view.sync_state = Some(
            snapshot
                .and_then(|value| value.phase)
                .unwrap_or(AccountSyncState::Idle),
        );
        view.retry_at = snapshot.and_then(|value| value.retry_at.clone());
    }

    /// New accounts join the normal background polling cadence. The initial
    /// manual request may start receiving before that deadline.
    pub(crate) fn register(&self, account: &str) {
        self.reset_with_poll(account, Some(Instant::now() + super::POLL));
    }

    pub(crate) fn reset(&self, account: &str) {
        self.reset_with_poll(account, None);
    }

    fn reset_with_poll(&self, account: &str, first_poll: Option<Instant>) {
        let mut snapshots = self
            .accounts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let snapshot = snapshots.entry(account.to_owned()).or_default();
        snapshot.generation = snapshot.generation.wrapping_add(1);
        snapshot.phase = None;
        snapshot.retry_at = None;
        snapshot.retry_deadline = None;
        snapshot.first_poll = first_poll;
        self.changes.notify_one();
    }

    pub(crate) fn generation(&self, account: &str) -> u64 {
        self.accounts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(account)
            .map_or(0, |snapshot| snapshot.generation)
    }

    pub(super) fn first_poll(&self, account: &str, generation: u64) -> Option<Instant> {
        self.accounts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(account)
            .filter(|activity| activity.generation == generation)?
            .first_poll
    }

    pub(super) fn retry_deadline(&self, account: &str, generation: u64) -> Option<Instant> {
        self.accounts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(account)
            .filter(|activity| activity.generation == generation)?
            .retry_deadline
    }

    pub(crate) fn set(
        &self,
        account: &str,
        generation: u64,
        phase: AccountSyncState,
        retry: Option<Duration>,
    ) {
        let mut snapshots = self
            .accounts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let snapshot = snapshots.entry(account.to_owned()).or_default();
        if snapshot.generation == generation {
            snapshot.phase = Some(phase);
            snapshot.retry_deadline = retry.and_then(|delay| Instant::now().checked_add(delay));
            snapshot.retry_at = retry
                .and_then(|delay| jiff::SignedDuration::try_from(delay).ok())
                .and_then(|delay| Timestamp::now().checked_add(delay).ok())
                .map(|at| format!("{at:.3}"));
        }
    }
}
