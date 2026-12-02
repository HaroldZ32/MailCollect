//! Background workers owned by the server process.

mod calendar;
pub mod extract;
pub mod idle;
pub(crate) mod junk;
pub mod outbox;
pub mod sync;

use std::{sync::Arc, time::Duration};

use mc_shared::error::ApiErrorCode;
use mc_store::db::StoreError;
use tokio::{sync::mpsc, task::JoinSet};

use crate::{error::ApiError, state::AppState};

const SYNC_SLOT: &str = "sync-worker";

pub fn start(state: &AppState) -> Result<JoinSet<()>, StoreError> {
    outbox::recover(state)?;
    let (sender, receiver) = mpsc::channel(64);
    let _previous = state.services.install(SYNC_SLOT, Arc::new(sender));
    let mut tasks = JoinSet::new();
    tasks.spawn(idle::supervise(state.clone(), receiver));
    tasks.spawn(outbox::run(state.clone()));
    tasks.spawn(extract::run(state.clone()));
    tasks.spawn(junk::run(state.clone()));
    tasks.spawn(calendar::run(state.clone()));
    Ok(tasks)
}

pub fn queue_sync(state: &AppState, account_id: String, full: bool) -> Result<(), ApiError> {
    let unavailable = || ApiError::new(ApiErrorCode::Internal, "同步队列暂不可用");
    let sender = state
        .services
        .service::<mpsc::Sender<idle::SyncCommand>>(SYNC_SLOT)
        .ok_or_else(unavailable)?;
    sender
        .try_send(idle::SyncCommand { account_id, full })
        .map_err(|_| unavailable())
}

pub async fn stop(mut tasks: JoinSet<()>) {
    if tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(result) = tasks.join_next().await {
            if result.is_err() {
                tracing::error!("background worker failed to shut down normally");
            }
        }
    })
    .await
    .is_err()
    {
        tasks.shutdown().await;
    }
}
