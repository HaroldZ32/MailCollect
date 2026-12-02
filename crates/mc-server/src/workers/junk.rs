//! Evaluate configured mail rules for newly received messages and retry failed moves.

use std::{collections::HashMap, sync::Mutex, time::Duration};

use mc_shared::{
    domain::FolderRole,
    events::{EmailEventData, ServerEvent},
};

use mc_rules::{
    classify::{self, ClassificationErrorCode, ClassificationOptions},
    date,
    fields::FieldContext,
    operators::OperatorContext,
    projection::{EmailMetadataSnapshot, EmailStateSnapshot, project_rule_email},
};
use mc_store::{
    db::StoreError,
    repos::{accounts, categories, junk, mail, profile, rules},
};

use crate::{
    routes::{
        llm::default_port,
        messages::junk::{Action, apply},
        rules::semantic_evaluator_for,
    },
    state::AppState,
};

#[derive(Default)]
pub(crate) struct PendingNotices(Mutex<HashMap<String, (u64, EmailEventData)>>);

impl PendingNotices {
    pub(crate) fn insert(&self, generation: u64, event: EmailEventData) {
        if let Ok(mut notices) = self.0.lock() {
            notices.insert(event.id.clone(), (generation, event));
        }
    }

    fn settle(&self, state: &AppState, id: &str, keep: bool) -> Result<(), StoreError> {
        // Serialize with sync's commit and publication of the original refresh event.
        let _lifecycle = state.services.lock_mail_lifecycle();
        let pending = self
            .0
            .lock()
            .ok()
            .and_then(|mut notices| notices.remove(id));
        let Some((generation, event)) = pending.filter(|_| keep) else {
            return Ok(());
        };
        if state.sync_activity.generation(&event.account_id) != generation {
            return Ok(());
        }
        let eligible = state.db.read(|conn| {
            let Some(message) = mail::get(conn, id)? else {
                return Ok(false);
            };
            if message.is_junk || message.is_read {
                return Ok(false);
            }
            let thread = message
                .thread_id
                .as_deref()
                .map(|id| mc_store::repos::threads::get(conn, id))
                .transpose()?
                .flatten();
            let folder = message
                .folder_id
                .as_deref()
                .map(|id| mc_store::repos::folders::by_id(conn, id))
                .transpose()?
                .flatten();
            Ok(!thread.is_some_and(|thread| thread.ignored)
                && folder.is_some_and(|folder| folder.role == FolderRole::Inbox))
        })?;
        if eligible {
            state.events.publish(ServerEvent::Email(event));
        }
        Ok(())
    }
}

pub(crate) async fn run(state: AppState) {
    let mut shutdown = state.shutdown.subscribe();
    let mut retry = tokio::time::interval(Duration::from_secs(15));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !*shutdown.borrow() {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = state.junk_ready.notified() => {},
            _ = retry.tick() => {},
        }
        // Let an in-flight move settle before shutdown so its confirmed result
        // can be persisted. The server owns the outer bounded shutdown wait.
        if *shutdown.borrow() {
            return;
        }
        let pending = match state.db.read(|conn| junk::due(conn, 50)) {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "cannot read junk queue");
                continue;
            }
        };
        for job in pending {
            if *shutdown.borrow() {
                return;
            }
            let decision = decide(&state, &job.message_id).await;
            let result = match decision {
                Decision::Move => match apply(
                    &state,
                    &job.message_id,
                    true,
                    Action::Automatic {
                        verify_source: job.verify_source,
                    },
                )
                .await
                {
                    Ok(_) => Ok(()),
                    Err(failure) => state
                        .db
                        .transaction(|tx| junk::retry(tx, &job.message_id, failure.verify_source)),
                },
                Decision::Keep => state.db.transaction(|tx| junk::finish(tx, &job.message_id)),
                Decision::Retry => state
                    .db
                    .transaction(|tx| junk::retry(tx, &job.message_id, false)),
            };
            if let Err(error) = state.junk_notices.settle(
                &state,
                &job.message_id,
                decision == Decision::Keep && result.is_ok(),
            ) {
                tracing::warn!(%error, "cannot settle junk notification");
            }
            if let Err(error) = result {
                tracing::warn!(%error, "cannot settle junk queue item");
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Move,
    Keep,
    Retry,
}

async fn decide(state: &AppState, id: &str) -> Decision {
    let snapshot = state.db.read(|conn| {
        let Some(detail) = mail::detail(conn, id)? else {
            return Ok(None);
        };
        let account = &detail.message.account_id;
        let selected = junk::rule_ids(conn)?;
        let rules: Vec<mc_shared::domain::Rule> = if selected.is_empty() {
            Vec::new()
        } else {
            rules::list_enabled(conn)?
                .into_iter()
                .filter(|rule| selected.contains(&rule.id))
                .collect()
        };
        let categories = if rules.is_empty() {
            Vec::new()
        } else {
            categories::list(conn)?
        };
        let profile = profile::get(conn)?;
        let email = accounts::get(conn, account)?.map(|account| account.account.email);
        let manual = junk::manual(conn, id)?;
        let blocked = junk::blocked(conn, account, &detail.message.from_email)?;
        Ok::<_, StoreError>(Some((
            detail, rules, categories, profile, email, manual, blocked,
        )))
    });
    let (detail, rules, categories, profile, account_email, manual, blocked) = match snapshot {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return Decision::Keep,
        Err(_) => return Decision::Retry,
    };
    if manual.is_some() || detail.message.is_junk {
        return Decision::Keep;
    }
    if blocked {
        return Decision::Move;
    }
    if rules.is_empty() {
        return Decision::Keep;
    }

    let raw = detail.message.to_raw_email();
    let snapshot = EmailStateSnapshot {
        folder: detail.folder,
        is_read: Some(detail.is_read),
    };
    let metadata = EmailMetadataSnapshot {
        received_at: detail.message.received_at,
        attachments: Some(detail.attachments),
    };
    let projected = project_rule_email(&raw, Some(&snapshot), Some(&metadata));
    let timezone =
        date::resolve_timezone(profile.as_ref().map(|profile| profile.timezone.as_str()));
    let mut identity = profile.map_or_else(Vec::new, |profile| profile.emails);
    identity.extend(account_email);
    let context = OperatorContext::new(
        FieldContext::new(identity),
        date::DateContext::from_now(timezone.timezone),
    );
    let semantic = match default_port(state) {
        Ok(port) => port.map(|port| semantic_evaluator_for(state, port)),
        Err(_) => None,
    };
    let options = ClassificationOptions {
        context: &context,
        semantic: semantic.as_ref(),
    };
    let classified = classify::classify_email(id, &projected, &rules, &categories, &options).await;
    if !classified.matches.is_empty() {
        return Decision::Move;
    }
    if classified.errors.iter().any(|error| {
        matches!(
            error.code,
            ClassificationErrorCode::SemanticUnavailable | ClassificationErrorCode::SemanticFailure
        )
    }) {
        Decision::Retry
    } else {
        Decision::Keep
    }
}
