//! Classify and extract at most 50 pending messages per batch.

#[cfg(test)]
mod tests;

use std::time::Duration;

use mc_pipeline::extract::{
    ClassifiedEmail, ExtractedTask, ExtractionError, ExtractionOutcome, extract_tasks,
};
use mc_rules::{
    classify::{self, ClassificationErrorCode, ClassificationOptions, ClassificationResult},
    date,
    fields::FieldContext,
    operators::OperatorContext,
    projection::{EmailMetadataSnapshot, EmailStateSnapshot, project_rule_email},
};
use mc_shared::{
    domain::{BroadcastKind, Category, RawEmail, Task},
    events::{ClassificationEventData, ErrorEventData, ExtractEventData, ServerEvent},
};
use mc_store::{
    db::StoreError,
    repos::{categories, mail, profile, rules, tags, todos},
};

use crate::{
    routes::{llm::default_port, rules::semantic_evaluator_for},
    state::AppState,
};

const BATCH_SIZE: u32 = 50;

pub async fn run(state: AppState) {
    let mut shutdown = state.shutdown.subscribe();
    let mut retry = tokio::time::interval(Duration::from_secs(60));
    while !*shutdown.borrow() {
        let requested = tokio::select! {
            _ = shutdown.changed() => return,
            _ = state.extract_ready.notified() => true,
            _ = retry.tick() => false,
        };
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = run_batch(&state, requested) => {},
        }
    }
}

async fn run_batch(state: &AppState, requested: bool) {
    let snapshot = state.db.read(|conn| {
        Ok((
            mail::pending_extraction(conn, BATCH_SIZE)?,
            rules::list_enabled(conn)?,
            categories::list(conn)?,
            profile::get(conn)?,
        ))
    });
    let Ok((pending, rules, categories, profile)) = snapshot else {
        error(state, "无法读取待抽取邮件");
        progress(state, 0, 0);
        return;
    };
    let total = u32::try_from(pending.len()).unwrap_or(BATCH_SIZE);
    if total == 0 {
        if requested {
            progress(state, 0, 0);
        }
        return;
    }
    let Some(identity) = profile.as_ref() else {
        if requested {
            error(state, "请先设置姓名和时区，再抽取待办");
            progress(state, 0, 0);
        }
        return;
    };
    progress(state, 0, total);
    let llm = match default_port(state) {
        Ok(llm) => llm,
        Err(_) => {
            error(state, "默认模型配置不可用");
            None
        }
    };
    let semantic = llm.clone().map(|port| semantic_evaluator_for(state, port));
    let timezone = date::resolve_timezone(Some(&identity.timezone));
    let context = OperatorContext::new(
        FieldContext::new(identity.emails.clone()),
        date::DateContext::from_now(timezone.timezone),
    );
    let options = ClassificationOptions {
        context: &context,
        semantic: semantic.as_ref(),
    };
    let mut successful = Vec::with_capacity(pending.len());
    let mut done = 0;

    for pending in pending {
        let detail = state.db.read(|conn| mail::detail(conn, &pending.id));
        match detail {
            Ok(Some(detail)) => {
                let raw = detail.message.to_raw_email();
                let snapshot = EmailStateSnapshot {
                    folder: detail.folder,
                    is_read: Some(pending.is_read),
                };
                let metadata = EmailMetadataSnapshot {
                    received_at: pending.received_at,
                    attachments: Some(detail.attachments),
                };
                let projected = project_rule_email(&raw, Some(&snapshot), Some(&metadata));
                let classification =
                    classify::classify_email(&raw.id, &projected, &rules, &categories, &options)
                        .await;
                if classification.errors.iter().any(|error| {
                    matches!(
                        error.code,
                        ClassificationErrorCode::SemanticUnavailable
                            | ClassificationErrorCode::SemanticFailure
                    )
                }) {
                    defer(state, &raw.id, "语义分类暂不可用，邮件保留待重试");
                } else if persist_classification(state, &raw, &classification).is_err() {
                    defer(state, &raw.id, "保存邮件分类失败");
                } else {
                    successful.push((raw, classification));
                    continue;
                }
            }
            Ok(None) => {}
            Err(_) => defer(state, &pending.id, "读取待抽取邮件失败"),
        }
        done += 1;
        progress(state, done, total);
    }

    let candidates: Vec<_> = successful
        .iter()
        .map(|(email, classification)| ClassifiedEmail {
            email,
            classification,
        })
        .collect();
    let outcomes = extract_tasks(&candidates, identity, llm.as_ref()).await;
    for (candidate, result) in candidates.into_iter().zip(outcomes) {
        let raw = candidate.email;
        match result.outcome {
            ExtractionOutcome::Failed(reason) => defer(
                state,
                &raw.id,
                match reason {
                    ExtractionError::MissingProvider => "未配置待办抽取模型",
                    ExtractionError::Model(_) => "模型未能完成邮件待办抽取",
                    ExtractionError::Time(_) => "无法解析邮件待办时间",
                },
            ),
            outcome => match persist_outcome(state, candidate, outcome, &categories) {
                Ok((tasks, classifications)) => {
                    if let Some(category_ids) = classifications {
                        publish_classification(state, raw, category_ids);
                    }
                    for task in tasks {
                        state.events.publish(ServerEvent::Task(Box::new(task)));
                    }
                }
                Err(_) => defer(state, &raw.id, "保存邮件待办失败"),
            },
        }
        done += 1;
        progress(state, done, total);
    }
}

fn persist_classification(
    state: &AppState,
    raw: &RawEmail,
    result: &ClassificationResult,
) -> Result<(), StoreError> {
    let hits: Vec<_> = result
        .tags
        .iter()
        .map(|tag| tags::CategoryHit {
            category_id: tag.category_id.clone(),
            rule_id: Some(tag.rule_id.clone()),
        })
        .collect();
    state
        .db
        .transaction(|tx| tags::replace_mail_categories(tx, &raw.id, &hits))?;
    publish_classification(state, raw, result.category_ids.clone());
    Ok(())
}

fn publish_classification(state: &AppState, raw: &RawEmail, category_ids: Vec<String>) {
    state
        .events
        .publish(ServerEvent::Classification(ClassificationEventData {
            email_id: raw.id.clone(),
            account_id: raw.account_id.clone(),
            category_ids,
        }));
}

fn persist_outcome(
    state: &AppState,
    candidate: ClassifiedEmail<'_>,
    outcome: ExtractionOutcome,
    categories: &[Category],
) -> Result<(Vec<Task>, Option<Vec<String>>), StoreError> {
    let raw = candidate.email;
    state.db.transaction(|tx| {
        let mut tasks = Vec::new();
        let mut category_ids = None;
        let note = match outcome {
            ExtractionOutcome::Skipped(_) => "skipped",
            ExtractionOutcome::NoTasks => "no tasks",
            ExtractionOutcome::Reminder(_) => {
                if !candidate.classification.broadcast
                    && let Some(category) = categories.iter().find(|category| category.broadcast)
                {
                    let mut hits: Vec<_> = candidate
                        .classification
                        .tags
                        .iter()
                        .map(|tag| tags::CategoryHit {
                            category_id: tag.category_id.clone(),
                            rule_id: Some(tag.rule_id.clone()),
                        })
                        .collect();
                    hits.push(tags::CategoryHit {
                        category_id: category.id.clone(),
                        rule_id: None,
                    });
                    tags::replace_mail_categories(tx, &raw.id, &hits)?;
                    category_ids = Some(hits.into_iter().map(|hit| hit.category_id).collect());
                }
                "broadcast reminder"
            }
            ExtractionOutcome::Tasks(extracted) => {
                for extracted in extracted {
                    let (todo, verified) = todo(raw, extracted);
                    let (task, created) = todos::create_extracted_idempotent(tx, &todo, verified)?;
                    if created {
                        tasks.push(task);
                    }
                }
                "extracted"
            }
            ExtractionOutcome::Failed(_) => {
                return Err(StoreError::Data(
                    "cannot persist failed extraction as complete".into(),
                ));
            }
        };
        crate::routes::rules::task_dates::retag(tx, &tasks)?;
        mail::mark_extracted(tx, &raw.id, Some(note))?;
        Ok((tasks, category_ids))
    })
}

fn todo(raw: &RawEmail, task: ExtractedTask) -> (todos::NewTodo, bool) {
    let time = task.time;
    (
        todos::NewTodo {
            title: task.title,
            detail: task.detail,
            owner: task.owner,
            owner_name: task.owner_name,
            kind: task.kind,
            origin: BroadcastKind::Personal,
            confidence: task.confidence,
            evidence_quote: task.evidence_quote,
            source_message_id: raw.id.clone(),
            thread_id: raw.thread_id.clone(),
            time_phrase: time.as_ref().and_then(|time| time.phrase.clone()),
            due_at: time.as_ref().and_then(|time| time.due_at.clone()),
            start_at: time.as_ref().and_then(|time| time.window_start.clone()),
            window_end: time.as_ref().and_then(|time| time.window_end.clone()),
            time_confidence: time.as_ref().map(|time| time.confidence),
            timezone: time.map(|time| time.timezone),
        },
        task.evidence_verified,
    )
}

fn defer(state: &AppState, id: &str, message: &str) {
    if state
        .db
        .transaction(|tx| mail::defer_extraction(tx, id))
        .is_err()
    {
        tracing::warn!(email_id = id, "could not defer extraction");
    }
    error(state, message);
}

fn error(state: &AppState, message: &str) {
    state.events.publish(ServerEvent::Error(ErrorEventData {
        message: message.to_owned(),
    }));
}

fn progress(state: &AppState, done: u32, total: u32) {
    state
        .events
        .publish(ServerEvent::Extract(ExtractEventData { done, total }));
}
