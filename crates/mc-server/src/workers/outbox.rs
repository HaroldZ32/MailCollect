//! Durable outbox delivery and retry scheduling.

use std::{sync::PoisonError, time::Duration};

use mc_mail::dispatch::OUTBOX_PARKED_RETRY_MS;
use mc_shared::domain::{OutboxItem, OutboxStatus};
use mc_store::{db::StoreError, repos::outbox};

use crate::{routes::send, state::AppState};

pub fn recover(state: &AppState) -> Result<(), StoreError> {
    state
        .db
        .transaction(|tx| outbox::recover(tx, &send::now_iso()))?;
    Ok(())
}

pub async fn run(state: AppState) {
    let mut shutdown = state.shutdown.subscribe();
    while !*shutdown.borrow() {
        match claim(&state) {
            Ok(Some(item)) => {
                let outcome = send::deliver_queued(&state, &item).await;
                loop {
                    match settle(&state, &item.id, &outcome) {
                        Ok(()) | Err(StoreError::NotFound(_)) => break,
                        Err(_) => tracing::error!(
                            outbox_id = item.id,
                            "could not persist delivery result"
                        ),
                    }
                    tokio::select! {
                        _ = shutdown.changed() => return,
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
            }
            Ok(None) => {
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = state.outbox_ready.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                }
            }
            Err(_) => {
                tracing::error!("could not claim an outbox item");
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                }
            }
        }
    }
}

fn claim(state: &AppState) -> Result<Option<OutboxItem>, StoreError> {
    let _transition = state
        .outbox_transition
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let item = state
        .db
        .transaction(|tx| outbox::claim_next(tx, &send::now_iso()))?;
    if let Some(item) = &item {
        send::announce(state, item, None, None);
    }
    Ok(item)
}

fn settle(
    state: &AppState,
    id: &str,
    outcome: &Result<Option<String>, send::DeliveryFailure>,
) -> Result<(), StoreError> {
    let _transition = state
        .outbox_transition
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let at = send::now_iso();
    match outcome {
        Ok(email_id) => {
            let item = state.db.transaction(|tx| match outbox::get(tx, id)? {
                Some(item) if item.status != OutboxStatus::Sent => {
                    outbox::mark_sent(tx, id, &at).map(Some)
                }
                _ => Ok(None),
            })?;
            if let Some(item) = item {
                send::remember_delivery(id, email_id.clone());
                send::announce(state, &item, email_id.clone(), None);
            }
        }
        Err(error) => {
            let delay = (!error.retryable).then_some(OUTBOX_PARKED_RETRY_MS);
            let item = state
                .db
                .transaction(|tx| outbox::mark_failed(tx, id, &error.message, delay, &at))?;
            send::announce(state, &item, None, item.last_error.clone());
        }
    }
    Ok(())
}
