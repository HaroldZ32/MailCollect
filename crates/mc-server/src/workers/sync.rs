//! Incremental mailbox fetches and atomic page checkpoints.

#[cfg(test)]
pub(super) mod tests;

use std::time::Duration;

use mc_mail::types::{FetchOptions, FetchResult, MailProvider, MailSource, RawEmail, SyncCursor};
use mc_shared::{
    api::AccountSyncState,
    domain::{FolderRole, SyncPhase, SyncProgress},
    events::{EmailEventData, ServerEvent},
};
use mc_store::{
    db::StoreError,
    repos::{accounts, folders, mail, sync_cursors, threads},
};
use uuid::Uuid;

use crate::{
    routes::{
        folders::{folder_catalog, persist_catalog},
        send::{now_iso, parse_message_ids},
    },
    state::AppState,
};

#[derive(Clone, Copy)]
pub(super) struct Observation {
    pub generation: u64,
    pub notify: bool,
    pub retry: Option<Duration>,
}

#[cfg(test)]
pub async fn run(state: &AppState, source: &dyn MailSource, account_id: &str, full: bool) -> bool {
    receive(state, source, account_id, full, None).await
}

pub(super) async fn receive(
    state: &AppState,
    source: &dyn MailSource,
    account_id: &str,
    full: bool,
    observation: Option<Observation>,
) -> bool {
    let _guard = state.services.lock_folders(account_id).await;
    let mut progress = Progress {
        state,
        account_id,
        fetched: 0,
        stored: 0,
        observation,
    };
    progress.status(AccountSyncState::Syncing);
    progress.publish(SyncPhase::Connect, None);
    let scopes = match load_scopes(state, source, account_id).await {
        Ok(scopes) => scopes,
        Err(message) => {
            progress.status(AccountSyncState::Offline);
            progress.publish(SyncPhase::Error, Some(message.into()));
            return false;
        }
    };
    let mut failures = 0;
    for (index, scope) in scopes.iter().enumerate() {
        if let Err(message) = progress.fetch_scope(source, scope, full).await {
            failures += 1;
            if failures == scopes.len() {
                progress.status(AccountSyncState::Offline);
            }
            progress.publish(
                SyncPhase::Error,
                Some(format!("文件夹 {}：{message}", index + 1)),
            );
        }
    }
    if failures != 0 && failures == scopes.len() {
        return false;
    }
    if failures == 0
        && state
            .db
            .transaction(|tx| accounts::set_last_sync(tx, account_id, &now_iso()))
            .is_err()
    {
        progress.status(AccountSyncState::Offline);
        progress.publish(SyncPhase::Error, Some("保存同步状态失败".into()));
        return false;
    }
    if progress.stored > 0 {
        progress.publish(SyncPhase::Extract, None);
        state.extract_ready.notify_one();
        state.junk_ready.notify_one();
    }
    progress.status(if failures == 0 {
        AccountSyncState::Idle
    } else {
        AccountSyncState::Offline
    });
    progress.publish(SyncPhase::Done, None);
    failures == 0
}

pub(super) fn unavailable(state: &AppState, account_id: &str, observation: Option<Observation>) {
    let progress = Progress {
        state,
        account_id,
        fetched: 0,
        stored: 0,
        observation,
    };
    progress.publish(SyncPhase::Connect, None);
    progress.status(AccountSyncState::Offline);
    progress.publish(
        SyncPhase::Error,
        Some("无法连接邮件账号，请检查连接设置".into()),
    );
}

async fn load_scopes(
    state: &AppState,
    source: &dyn MailSource,
    account_id: &str,
) -> Result<Vec<folders::FolderRecord>, &'static str> {
    let snapshot = source
        .folder_tree()
        .await
        .map_err(|_| "无法读取邮件文件夹")?;
    let catalog = folder_catalog(account_id, snapshot);
    persist_catalog(state, account_id, &catalog).map_err(|_| "保存文件夹列表失败")
}

struct Progress<'a> {
    state: &'a AppState,
    account_id: &'a str,
    fetched: u32,
    stored: u32,
    observation: Option<Observation>,
}

impl Progress<'_> {
    fn status(&self, phase: AccountSyncState) {
        if let Some(observation) = self.observation {
            let retry = if phase == AccountSyncState::Offline {
                observation.retry
            } else {
                None
            };
            self.state
                .sync_activity
                .set(self.account_id, observation.generation, phase, retry);
        }
    }

    fn publish(&self, phase: SyncPhase, message: Option<String>) {
        self.state.events.publish(ServerEvent::Sync(SyncProgress {
            account_id: self.account_id.to_owned(),
            phase,
            fetched: self.fetched,
            stored: self.stored,
            message,
        }));
    }

    async fn fetch_scope(
        &mut self,
        source: &dyn MailSource,
        scope: &folders::FolderRecord,
        full: bool,
    ) -> Result<(), &'static str> {
        let mut since = if full {
            None
        } else {
            self.state
                .db
                .read(|conn| sync_cursors::get(conn, self.account_id, &scope.path))
                .map_err(|_| "读取同步游标失败")?
                .map(SyncCursor::new)
        };
        let mut notify = self
            .observation
            .is_some_and(|observation| observation.notify)
            && since.is_some()
            && scope.role == FolderRole::Inbox;
        loop {
            let page = source
                .fetch_folder(
                    &scope.path,
                    FetchOptions {
                        since: since.clone(),
                        ..FetchOptions::default()
                    },
                )
                .await
                .map_err(|_| "邮件拉取失败")?;
            self.fetched = self
                .fetched
                .saturating_add(u32::try_from(page.emails.len()).unwrap_or(u32::MAX));
            self.publish(SyncPhase::Fetch, None);
            let has_more = page.has_more;
            if has_more && (page.cursor.is_none() || page.cursor == since) {
                return Err("邮件服务返回了无法继续的游标");
            }
            if source.provider() == MailProvider::Imap {
                notify &= uid_validity(since.as_ref())
                    .is_some_and(|before| Some(before) == uid_validity(page.cursor.as_ref()));
            }
            since = self
                .store_page(source.provider(), scope, page, notify)
                .map_err(|_| "保存邮件或同步游标失败")?;
            self.publish(SyncPhase::Store, None);
            if !has_more {
                self.state
                    .db
                    .transaction(|tx| {
                        folders::mark_synced(tx, self.account_id, &scope.path, &now_iso())
                    })
                    .map_err(|_| "保存文件夹同步状态失败")?;
                return Ok(());
            }
        }
    }

    fn store_page(
        &mut self,
        provider: MailProvider,
        scope: &folders::FolderRecord,
        page: FetchResult,
        notify: bool,
    ) -> Result<Option<SyncCursor>, StoreError> {
        let _connection = self.state.services.lock_mail_lifecycle();
        if self.observation.is_some_and(|value| {
            self.state.sync_activity.generation(self.account_id) != value.generation
        }) {
            return Err(StoreError::Conflict(
                "account changed during sync".to_owned(),
            ));
        }
        let validity = uid_validity(page.cursor.as_ref());
        let (inserted, invites) = self.state.db.transaction(|tx| {
            let mut inserted = Vec::new();
            let mut invites = Vec::new();
            let zone = mc_store::repos::profile::get(tx)?
                .map_or_else(|| "UTC".to_owned(), |profile| profile.timezone);
            let has_junk_rules = notify && !mc_store::repos::junk::rule_ids(tx)?.is_empty();
            let mut originals = page.raw_mime_by_uid;
            for mut raw in page.emails {
                let original = originals.remove(&raw.uid);
                if original.as_ref().is_some_and(|bytes| {
                    mc_mail::security::inspect(&bytes.0).encryption
                        != mc_shared::security::Encryption::None
                }) {
                    raw.body_text.clear();
                    raw.has_attachments = false;
                }
                let hint = raw.thread_id.take().filter(|hint| !hint.trim().is_empty());
                let received_at = page.received_at_by_uid.get(&raw.uid).map(|at| iso(*at));
                let message = new_message(provider, scope, validity, raw, received_at)?;
                let outcome = mail::upsert(tx, &message)?;
                if let Some(original) = original {
                    mc_store::repos::eml::remember_raw(tx, &outcome.message.id, &original.0)?;
                    invites.extend(crate::routes::calendar::receive(
                        tx,
                        &outcome.message.account_id,
                        &outcome.message.id,
                        &original.0,
                        &zone,
                    )?);
                }
                match hint {
                    Some(hint) if matches!(provider, MailProvider::Graph | MailProvider::Ews) => {
                        let existing = outcome.message.thread_id.as_deref();
                        if !existing.is_some_and(|id| id.starts_with("provider-thread:")) {
                            let thread = threads::ensure_provider(
                                tx,
                                &message.account_id,
                                provider.as_str(),
                                &hint,
                                &message.subject,
                            )?;
                            if !threads::assign_message(tx, &thread.id, &outcome.message.id)? {
                                return Err(StoreError::Data(
                                    "cannot assign fetched message to thread".into(),
                                ));
                            }
                        }
                    }
                    _ if outcome.inserted || outcome.message.thread_id.is_none() => {
                        threads::attach_rfc(tx, &outcome.message)?
                    }
                    _ => {}
                }
                if outcome.inserted {
                    if scope.role == FolderRole::Inbox {
                        mc_store::repos::junk::enqueue(tx, &outcome.message.id)?;
                    }
                    let ignored = if notify {
                        let linked = mail::get(tx, &outcome.message.id)?
                            .and_then(|message| message.thread_id);
                        linked
                            .as_deref()
                            .map(|id| threads::get(tx, id))
                            .transpose()?
                            .flatten()
                            .is_some_and(|thread| thread.ignored)
                    } else {
                        false
                    };
                    let notify = notify
                        && !ignored
                        && !outcome.message.is_junk
                        && !outcome.message.is_read
                        && !mc_store::repos::junk::blocked(
                            tx,
                            &message.account_id,
                            &message.from_email,
                        )?;
                    inserted.push((
                        notify && has_junk_rules,
                        EmailEventData {
                            id: outcome.message.id,
                            account_id: message.account_id,
                            subject: message.subject,
                            from_name: notify.then_some(message.from_name).flatten(),
                            from_email: notify.then_some(message.from_email),
                            notify: notify.then_some(true),
                        },
                    ));
                }
            }
            if let Some(cursor) = &page.cursor {
                sync_cursors::set(
                    tx,
                    self.account_id,
                    &scope.path,
                    cursor.as_str(),
                    &now_iso(),
                )?;
            }
            Ok((inserted, invites))
        })?;
        for changes in invites {
            crate::routes::calendar::publish_changes(self.state, changes);
        }
        self.stored = self
            .stored
            .saturating_add(u32::try_from(inserted.len()).unwrap_or(u32::MAX));
        for (defer, email) in inserted {
            let event = if defer && let Some(observation) = self.observation {
                let refresh = EmailEventData {
                    id: email.id.clone(),
                    account_id: email.account_id.clone(),
                    subject: email.subject.clone(),
                    from_name: None,
                    from_email: None,
                    notify: None,
                };
                self.state
                    .junk_notices
                    .insert(observation.generation, email);
                refresh
            } else {
                email
            };
            self.state.events.publish(ServerEvent::Email(event));
        }
        Ok(page.cursor)
    }
}

fn uid_validity(cursor: Option<&SyncCursor>) -> Option<u32> {
    cursor
        .and_then(|cursor| cursor.as_str().split_once(':'))
        .and_then(|(validity, _)| validity.parse().ok())
}

fn iso(at: jiff::Timestamp) -> String {
    format!("{at:.3}")
}

fn new_message(
    provider: MailProvider,
    scope: &folders::FolderRecord,
    validity: Option<u32>,
    mut raw: RawEmail,
    received_at: Option<String>,
) -> Result<mail::NewMessage, StoreError> {
    let (remote_key, uid, uid_validity, pop3_uidl) = match provider {
        MailProvider::Imap => {
            let uid_number = raw
                .uid
                .parse()
                .map_err(|_| StoreError::Data("missing IMAP UID".into()))?;
            let validity =
                validity.ok_or_else(|| StoreError::Data("missing IMAP UIDVALIDITY".into()))?;
            (
                mail::imap_remote_key(&scope.path, validity, uid_number),
                Some(raw.uid),
                Some(validity),
                None,
            )
        }
        MailProvider::Pop3 => (mail::pop3_remote_key(&raw.uid), None, None, Some(raw.uid)),
        MailProvider::Graph => (mail::graph_remote_key(&raw.uid), Some(raw.uid), None, None),
        MailProvider::Ews => (mail::ews_remote_key(&raw.uid), Some(raw.uid), None, None),
    };
    let reply_to = raw
        .headers
        .remove("reply-to")
        .map_or_else(Vec::new, |value| mc_mail::mime::parse_reply_to(&value));
    let ids = |header| {
        raw.headers
            .get(header)
            .map_or_else(Vec::new, |value| parse_message_ids(value))
    };
    Ok(mail::NewMessage {
        id: Uuid::new_v4().to_string(),
        account_id: scope.account_id.clone(),
        folder_id: Some(scope.id.clone()),
        thread_id: None,
        remote_key,
        uid,
        uid_validity,
        pop3_uidl,
        provider_ref: None,
        message_id: raw.message_id,
        in_reply_to: ids("in-reply-to").into_iter().next(),
        references: ids("references"),
        from_name: raw.from_name,
        from_email: raw.from_email,
        to: raw.to,
        cc: raw.cc,
        bcc: Vec::new(),
        reply_to,
        subject: raw.subject,
        snippet: None,
        body_text: raw.body_text,
        body_html: None,
        keywords: Vec::new(),
        has_attachments: raw.has_attachments,
        is_read: matches!(scope.role, FolderRole::Sent | FolderRole::Drafts),
        is_starred: false,
        is_junk: scope.role == FolderRole::Junk,
        is_draft: scope.role == FolderRole::Drafts,
        is_answered: false,
        is_forwarded: false,
        size_bytes: None,
        headers: raw.headers,
        sent_at: iso(raw.sent_at),
        received_at,
    })
}
