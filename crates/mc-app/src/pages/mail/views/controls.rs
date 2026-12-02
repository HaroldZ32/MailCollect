mod render;

use std::collections::{BTreeMap, BTreeSet};

use iced::Task;
use mc_shared::api::{
    MessageListItem,
    m2_mail_actions::{
        BulkAction, BulkReceipt, BulkRequest, Direction, ExplicitBulk, Flag, FlagReceipt, Layout,
        Preferences, PreferencesPatch, PreferencesResponse, Sort, ViewBulk,
    },
    m2_views::{ViewFolders, ViewRow},
};

use super::{Action, ViewKind};
use crate::net::NetError;
use crate::pages::mail::{Mailbox, Message, path_segment};

#[derive(Debug, Clone)]
pub enum Event {
    Toggle {
        id: String,
        account: String,
        checked: bool,
    },
    SelectVisible,
    Clear,
    Layout(Layout),
    Sort(Sort),
    PreferencesLoaded(u64, Result<PreferencesResponse, NetError>),
    PreferencesSaved(Result<PreferencesResponse, NetError>),
    Star(String, bool),
    Starred(String, Result<FlagReceipt, NetError>),
    Apply(BulkAction),
    MarkAllRead,
    Folders(Result<ViewFolders, NetError>),
    MoveTo(Destination),
    Completed(u64, Result<BulkReceipt, NetError>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    id: String,
    account: String,
    label: String,
}

impl std::fmt::Display for Destination {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.label)
    }
}

#[derive(Default)]
pub(super) struct Controls {
    pub(super) prefs: Preferences,
    selected: BTreeMap<String, String>,
    pending_stars: BTreeSet<String>,
    batch_busy: bool,
    destinations: Vec<Destination>,
    preferences_revision: u64,
    pub(super) preferences_busy: bool,
    queued_pin: Option<PreferencesPatch>,
    scope_revision: u64,
    notice: Option<(crate::theme::Severity, String)>,
}

impl Controls {
    pub(super) fn is_selected(&self, id: &str) -> bool {
        self.selected.contains_key(id)
    }

    pub(in crate::pages::mail) fn changed_scope(&mut self) {
        self.scope_revision += 1;
        self.selected.clear();
        self.destinations.clear();
        self.notice = None;
    }
}

fn wrap(event: Event) -> Message {
    Message::Views(Action::Controls(event))
}

impl Mailbox {
    pub(in crate::pages::mail) fn load_view_preferences(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.m2.controls.preferences_revision += 1;
        let revision = self.m2.controls.preferences_revision;
        Task::perform(
            async move { client.get_json("/api/views/preferences").await },
            move |result| wrap(Event::PreferencesLoaded(revision, result)),
        )
    }

    pub(super) fn update_view_controls(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Toggle {
                id,
                account,
                checked,
            } => {
                if checked {
                    self.m2.controls.selected.insert(id, account);
                } else {
                    self.m2.controls.selected.remove(&id);
                }
                self.load_bulk_destinations()
            }
            Event::SelectVisible => {
                for item in &self.m2.rows {
                    match item {
                        ViewRow::Message { message } => select(&mut self.m2.controls, message),
                        ViewRow::Thread { id, .. } => {
                            if let Some(Some(thread)) = self.m2.expanded.get(id) {
                                for message in &thread.items {
                                    select(&mut self.m2.controls, message);
                                }
                            }
                        }
                    }
                }
                self.load_bulk_destinations()
            }
            Event::Clear => {
                self.m2.controls.selected.clear();
                Task::none()
            }
            Event::Layout(layout) => self.save_preferences(PreferencesPatch {
                layout: Some(layout),
                ..PreferencesPatch::default()
            }),
            Event::Sort(sort) => {
                let preferences = self.m2.controls.prefs;
                let direction =
                    if preferences.sort == sort && preferences.direction == Direction::Desc {
                        Direction::Asc
                    } else {
                        Direction::Desc
                    };
                self.save_preferences(PreferencesPatch {
                    sort: Some(sort),
                    direction: Some(direction),
                    ..PreferencesPatch::default()
                })
            }
            Event::PreferencesLoaded(revision, result)
                if revision == self.m2.controls.preferences_revision
                    && !self.m2.controls.preferences_busy =>
            {
                self.finish_preferences(result, true)
            }
            Event::PreferencesLoaded(..) => Task::none(),
            Event::PreferencesSaved(result) => {
                self.m2.controls.preferences_busy = false;
                let task = self.finish_preferences(result, false);
                let queued = match self.m2.controls.queued_pin.take() {
                    Some(patch) => self.save_preferences(patch),
                    None => {
                        self.m2.quick.pin_intent = None;
                        Task::none()
                    }
                };
                Task::batch([task, queued])
            }
            Event::Star(id, value) => self.start_star(id, value),
            Event::Starred(id, result) => self.finish_star(&id, result),
            Event::Apply(action) => self.start_batch(BulkRequest::Explicit(ExplicitBulk {
                ids: self.m2.controls.selected.keys().cloned().collect(),
                action,
            })),
            Event::MarkAllRead => self.mark_view_read(),
            Event::Folders(Ok(folders)) => {
                self.m2.controls.destinations = folders
                    .items
                    .into_iter()
                    .filter(|view| view.kind == ViewKind::Folder)
                    .filter_map(|view| view.folders.into_iter().next())
                    .map(|folder| Destination {
                        id: folder.id,
                        account: folder.account_id,
                        label: folder.path,
                    })
                    .collect();
                Task::none()
            }
            Event::Folders(Err(error)) => {
                self.m2.controls.notice = Some((crate::theme::Severity::Danger, error.to_string()));
                Task::none()
            }
            Event::MoveTo(folder) => self.update_view_controls(Event::Apply(BulkAction::Move {
                folder_id: folder.id,
            })),
            Event::Completed(revision, result) => self.finish_batch(revision, result),
        }
    }

    fn load_bulk_destinations(&self) -> Task<Message> {
        if self.m2.controls.selected.is_empty() || !self.m2.controls.destinations.is_empty() {
            return Task::none();
        }
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        Task::perform(
            async move { client.get_json("/api/views?mode=all").await },
            |result| wrap(Event::Folders(result)),
        )
    }

    pub(super) fn save_preferences(&mut self, patch: PreferencesPatch) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        if self.m2.controls.preferences_busy {
            if patch.filter_pinned.is_some() {
                self.m2.controls.queued_pin = Some(patch);
            }
            return Task::none();
        }
        self.m2.controls.preferences_busy = true;
        self.m2.controls.preferences_revision += 1;
        Task::perform(
            async move { client.put_json("/api/views/preferences", &patch).await },
            |result| wrap(Event::PreferencesSaved(result)),
        )
    }

    fn finish_preferences(
        &mut self,
        result: Result<PreferencesResponse, NetError>,
        restore: bool,
    ) -> Task<Message> {
        match result {
            Ok(response) => {
                let old = std::mem::replace(&mut self.m2.controls.prefs, response.preferences);
                let mut restored = false;
                if restore
                    && response.preferences.filter_pinned
                    && let Some(filters) = response.pinned_filters
                {
                    self.filters.unread_only = filters.unread_only.then_some(true);
                    self.m2.quick.restore(filters);
                    restored = true;
                }
                if restored
                    || old.sort != response.preferences.sort
                    || old.direction != response.preferences.direction
                {
                    return self.fetch_view(false);
                }
            }
            Err(error) => {
                self.m2.controls.notice = Some((crate::theme::Severity::Danger, error.to_string()))
            }
        }
        Task::none()
    }

    fn start_star(&mut self, id: String, value: bool) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        if !self.m2.controls.pending_stars.insert(id.clone()) {
            return Task::none();
        }
        let endpoint = format!("/api/messages/{}/flag", path_segment(&id));
        Task::perform(
            async move {
                client
                    .patch_json(&endpoint, &Flag { is_starred: value })
                    .await
            },
            move |result| wrap(Event::Starred(id.clone(), result)),
        )
    }

    fn finish_star(&mut self, id: &str, result: Result<FlagReceipt, NetError>) -> Task<Message> {
        self.m2.controls.pending_stars.remove(id);
        match result {
            Ok(flag) => {
                self.m2.controls.notice = flag
                    .warning
                    .map(|warning| (crate::theme::Severity::Warning, warning));
                for item in &mut self.m2.rows {
                    let item = match item {
                        ViewRow::Message { message } => message,
                        ViewRow::Thread { latest, .. } => latest,
                    };
                    if item.id == id {
                        item.is_starred = Some(flag.is_starred);
                    }
                }
                for detail in self.m2.expanded.values_mut().flatten() {
                    if let Some(item) = detail.items.iter_mut().find(|item| item.id == id) {
                        item.is_starred = Some(flag.is_starred);
                    }
                }
            }
            Err(error) => {
                self.m2.controls.notice = Some((crate::theme::Severity::Danger, error.to_string()))
            }
        }
        Task::none()
    }

    fn mark_view_read(&mut self) -> Task<Message> {
        let Some(view) = self.m2.active.as_ref() else {
            return Task::none();
        };
        let filters = self.current_view_filters();
        self.start_batch(BulkRequest::View(ViewBulk {
            view_id: view.id.clone(),
            filters,
            action: BulkAction::Read { is_read: true },
        }))
    }

    fn start_batch(&mut self, request: BulkRequest) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        if self.m2.controls.batch_busy
            || matches!(&request, BulkRequest::Explicit(request) if request.ids.is_empty())
        {
            return Task::none();
        }
        self.m2.controls.batch_busy = true;
        self.m2.controls.notice = None;
        let scope = self.m2.controls.scope_revision;
        Task::perform(
            async move { client.post_json("/api/messages/bulk", &request).await },
            move |result| wrap(Event::Completed(scope, result)),
        )
    }

    fn finish_batch(
        &mut self,
        revision: u64,
        result: Result<BulkReceipt, NetError>,
    ) -> Task<Message> {
        use crate::theme::Severity;
        self.m2.controls.batch_busy = false;
        match result {
            Ok(receipt) => {
                let mut ok = 0;
                let mut issues = Vec::new();
                for item in receipt.items {
                    if item.ok {
                        ok += 1;
                        if revision == self.m2.controls.scope_revision {
                            self.m2.controls.selected.remove(&item.id);
                        }
                        if let Some(Some(warning)) = item.warning {
                            issues.push(warning);
                        }
                    } else if let Some(error) = item.error {
                        issues.push(error.message().to_owned());
                    }
                }
                let summary = format!("{ok} 封邮件已处理");
                self.m2.controls.notice = Some(if issues.is_empty() {
                    (Severity::Success, summary)
                } else {
                    (
                        Severity::Warning,
                        format!("{summary} · {} 项需注意 · {}", issues.len(), issues[0]),
                    )
                });
                Task::batch([
                    self.load_folders(),
                    self.load_views(),
                    self.fetch_view(false),
                ])
            }
            Err(error) => {
                self.m2.controls.notice = Some((Severity::Danger, error.to_string()));
                Task::none()
            }
        }
    }
}

fn select(controls: &mut Controls, message: &MessageListItem) {
    controls
        .selected
        .insert(message.id.clone(), message.account_id.clone());
}
