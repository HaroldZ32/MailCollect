mod controls;
mod quick;
mod render;
mod shortcuts;
pub(super) use render::account_color;

use iced::Task;
use mc_shared::api::m2_mail_actions::ViewFilters;
use mc_shared::api::m2_views::{
    OpenedFolder, ThreadDetail, ThreadView, UpdateIgnored, ViewFolder, ViewFolders, ViewKind,
    ViewMode, ViewPage, ViewRow,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

use super::{Mailbox, Message, PAGE_SIZE, path_segment};
use crate::net::NetError;

#[derive(Debug, Clone)]
pub enum Action {
    Controls(controls::Event),
    Quick(quick::Event),
    NextMembers(u64, Result<ThreadDetail, NetError>),
    Mode(Mode),
    Catalog(u64, Result<ViewFolders, NetError>),
    Select(String),
    Page(u64, bool, Result<ViewPage, NetError>),
    More,
    Threaded(Choice),
    ShowIgnored(bool),
    Toggle(String),
    Members(u64, String, Result<ThreadDetail, NetError>),
    Ignore(String, bool),
    Ignored(Result<ThreadResponse, NetError>),
    Recorded(Result<serde_json::Value, NetError>),
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThreadResponse {
    thread: ThreadView,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Mode(pub ViewMode);

impl std::fmt::Display for Mode {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self.0 {
            ViewMode::All => "全部文件夹",
            ViewMode::Unified => "统一文件夹",
            ViewMode::Unread => "未读文件夹",
            ViewMode::Favorite => "收藏文件夹",
            ViewMode::Recent => "最近文件夹",
        })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    #[default]
    Folder,
    Grouped,
    Flat,
}

impl std::fmt::Display for Choice {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Folder => "按文件夹设置",
            Self::Grouped => "按会话显示",
            Self::Flat => "逐封显示",
        })
    }
}

pub(super) struct Views {
    controls: controls::Controls,
    quick: quick::Quick,
    seeking_unread: bool,
    mode: Mode,
    pub(super) active: Option<ViewFolder>,
    folders: Vec<ViewFolder>,
    rows: Vec<ViewRow>,
    cursor: Option<String>,
    catalog: u64,
    epoch: u64,
    loading: bool,
    threaded: Choice,
    include_ignored: bool,
    expanded: BTreeMap<String, Option<ThreadDetail>>,
    pending_ignores: BTreeSet<String>,
    error: Option<String>,
    catalog_error: Option<String>,
    select_default: bool,
    catalog_available: bool,
}

impl Default for Views {
    fn default() -> Self {
        Self {
            controls: controls::Controls::default(),
            quick: quick::Quick::default(),
            seeking_unread: false,
            mode: Mode(ViewMode::Unified),
            active: None,
            folders: Vec::new(),
            rows: Vec::new(),
            cursor: None,
            catalog: 0,
            epoch: 0,
            loading: false,
            threaded: Choice::Folder,
            include_ignored: false,
            expanded: BTreeMap::new(),
            pending_ignores: BTreeSet::new(),
            error: None,
            catalog_error: None,
            select_default: true,
            catalog_available: false,
        }
    }
}

impl Mailbox {
    pub(super) fn extension_view_ids(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.m2
            .rows
            .iter()
            .flat_map(|row| match row {
                ViewRow::Message { message } => vec![message.id.clone()],
                ViewRow::Thread { id, latest, .. } => {
                    let mut ids = vec![latest.id.clone()];
                    if let Some(Some(detail)) = self.m2.expanded.get(id) {
                        ids.extend(detail.items.iter().map(|item| item.id.clone()));
                    }
                    ids
                }
            })
            .filter(|id| seen.insert(id.clone()))
            .take(100)
            .collect()
    }

    pub(super) fn reset_view_selection(&mut self) {
        self.m2.controls.changed_scope();
    }

    pub(super) fn show_views(&self) -> bool {
        self.m2.active.is_some() || self.m2.catalog_available && self.m2.select_default
    }

    pub(super) fn load_views(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.m2.catalog += 1;
        let epoch = self.m2.catalog;
        let mut path = format!("/api/views?mode={}", self.m2.mode.0.as_str());
        if let Some(account) = self.filters.account_id.as_deref() {
            path.push_str(&format!("&accountId={}", path_segment(account)));
        }
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Views(Action::Catalog(epoch, result))
        })
    }

    pub(super) fn reset_views(&mut self, auto: bool) {
        self.m2.controls.changed_scope();
        self.m2.seeking_unread = false;
        if !self.quick_is_pinned() {
            self.m2.quick = quick::Quick::default();
            self.filters.unread_only = None;
        }
        self.m2.active = None;
        self.m2.epoch += 1;
        self.m2.rows.clear();
        self.m2.expanded.clear();
        self.m2.cursor = None;
        self.m2.loading = false;
        self.m2.error = None;
        self.m2.select_default = auto;
        if auto {
            self.m2.folders.clear();
        }
    }

    fn current_view_filters(&self) -> ViewFilters {
        ViewFilters {
            search: self.filters.search.clone(),
            category_ids: self.filters.category_ids.clone().unwrap_or_default(),
            unread_only: self.filters.unread_only == Some(true),
            include_ignored: self.m2.include_ignored,
            threaded: match self.m2.threaded {
                Choice::Folder => None,
                Choice::Grouped => Some(true),
                Choice::Flat => Some(false),
            },
            ..self.m2.quick.applied.clone()
        }
    }

    fn filter_path(&self, cursor: Option<&str>) -> String {
        let filters = self.current_view_filters();
        let prefs = self.m2.controls.prefs;
        let mut pairs = vec![
            format!("limit={PAGE_SIZE}"),
            format!("sort={}", prefs.sort.as_str()),
            format!("direction={}", prefs.direction.as_str()),
        ];
        for (key, value) in [
            ("cursor", cursor),
            ("search", filters.search.as_deref()),
            ("from", filters.from.as_deref()),
            ("to", filters.to.as_deref()),
            ("subject", filters.subject.as_deref()),
            ("body", filters.body.as_deref()),
        ] {
            if let Some(value) = value {
                pairs.push(format!("{key}={}", path_segment(value)));
            }
        }
        for (key, enabled) in [
            ("unreadOnly", filters.unread_only),
            ("includeIgnored", filters.include_ignored),
            ("starredOnly", filters.starred_only),
            ("contactOnly", filters.contact_only),
            ("taggedOnly", filters.tagged_only),
            ("hasAttachments", filters.has_attachments),
        ] {
            if enabled {
                pairs.push(format!("{key}=1"));
            }
        }
        if let Some(threaded) = filters.threaded {
            pairs.push(format!("threaded={}", u8::from(threaded)));
        }
        pairs.extend(
            filters
                .category_ids
                .iter()
                .map(|id| format!("categoryIds={}", path_segment(id))),
        );
        pairs.join("&")
    }

    pub(super) fn fetch_view(&mut self, append: bool) -> Task<Message> {
        let (Some(client), Some(active)) = (self.client.clone(), self.m2.active.as_ref()) else {
            return Task::none();
        };
        if append && (self.m2.loading || self.m2.cursor.is_none()) {
            return Task::none();
        }
        if !append {
            self.m2.seeking_unread = false;
            self.m2.epoch += 1;
            self.m2.cursor = None;
            self.m2.expanded.clear();
        }
        let query = self.filter_path(self.m2.cursor.as_deref());
        let path = format!("/api/views/{}/messages?{query}", path_segment(&active.id));
        let epoch = self.m2.epoch;
        self.m2.loading = true;
        self.m2.error = None;
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Views(Action::Page(epoch, append, result))
        })
    }

    pub(super) fn open_native_folder(&mut self, path: Option<String>) -> Task<Message> {
        let folder = self.folders.iter().find(|folder| {
            path.as_deref().map_or(
                folder.role == mc_shared::domain::FolderRole::Inbox,
                |path| path == folder.path,
            )
        });
        if let Some(folder) = folder {
            let source = mc_shared::api::m2_views::FolderRef {
                id: folder.id.clone(),
                account_id: folder.account_id.clone(),
                path: folder.path.clone(),
                name: folder.name.clone(),
                parent_id: folder.parent_id.clone(),
            };
            return self.open_view(
                ViewFolder {
                    id: folder.id.clone(),
                    label: folder.name.clone(),
                    kind: ViewKind::Folder,
                    role: Some(folder.role),
                    folders: vec![source],
                    unread: folder.unread,
                },
                true,
            );
        }
        self.reset_views(false);
        self.filters.folder = path;
        self.reload_page()
    }

    fn open_view(&mut self, folder: ViewFolder, record_opening: bool) -> Task<Message> {
        self.reset_views(false);
        self.filters.folder = (folder.kind == ViewKind::Folder)
            .then(|| folder.folders.first().map(|folder| folder.path.clone()))
            .flatten();
        let physical =
            (record_opening && folder.kind == ViewKind::Folder).then(|| folder.id.clone());
        self.m2.active = Some(folder);
        self.stale = false;
        let record = match (self.client.clone(), physical) {
            (Some(client), Some(folder_id)) => Task::perform(
                async move {
                    client
                        .put_json("/api/views/recent", &OpenedFolder { folder_id })
                        .await
                },
                |result| Message::Views(Action::Recorded(result)),
            ),
            _ => Task::none(),
        };
        Task::batch([self.fetch_view(false), record])
    }

    pub(super) fn update_views(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Controls(event) => self.update_view_controls(event),
            Action::Quick(event) => self.update_quick(event),
            Action::NextMembers(epoch, Ok(detail)) if epoch == self.m2.epoch => {
                self.m2
                    .expanded
                    .insert(detail.thread.id.clone(), Some(detail));
                self.open_next_unread()
            }
            Action::NextMembers(epoch, Err(error)) if epoch == self.m2.epoch => {
                self.m2.error = Some(error.to_string());
                Task::none()
            }
            Action::NextMembers(..) => Task::none(),
            Action::Mode(mode) => {
                self.m2.mode = mode;
                self.reset_views(true);
                self.load_views()
            }
            Action::Catalog(epoch, result) if epoch == self.m2.catalog => self.finish_views(result),
            Action::Select(id) => {
                if let Some(folder) = self
                    .m2
                    .folders
                    .iter()
                    .find(|folder| folder.id == id)
                    .cloned()
                {
                    return self.open_view(folder, true);
                }
                Task::none()
            }
            Action::Page(epoch, append, result) if epoch == self.m2.epoch => {
                let seek = std::mem::take(&mut self.m2.seeking_unread) && result.is_ok();
                self.finish_view_page(append, result);
                let columns = self.refresh_extension_columns();
                if seek {
                    Task::batch([columns, self.open_next_unread()])
                } else {
                    columns
                }
            }
            Action::More => self.fetch_view(true),
            Action::Threaded(choice) => {
                self.m2.threaded = choice;
                self.m2.controls.changed_scope();
                self.fetch_view(false)
            }
            Action::ShowIgnored(show) => {
                self.m2.include_ignored = show;
                self.m2.controls.changed_scope();
                self.fetch_view(false)
            }
            Action::Toggle(id) => self.toggle_members(id),
            Action::Members(epoch, id, result)
                if epoch == self.m2.epoch && self.m2.expanded.contains_key(&id) =>
            {
                match result {
                    Ok(detail) => {
                        self.m2.expanded.insert(id, Some(detail));
                    }
                    Err(error) => {
                        self.m2.expanded.remove(&id);
                        self.m2.error = Some(error.to_string());
                    }
                }
                self.refresh_extension_columns()
            }
            Action::Ignore(id, ignored) => self.set_thread_ignored(id, ignored),
            Action::Ignored(result) => match result {
                Ok(result) => {
                    self.m2.pending_ignores.remove(&result.thread.id);
                    self.fetch_view(false)
                }
                Err(error) => {
                    self.m2.pending_ignores.clear();
                    self.m2.error = Some(error.to_string());
                    Task::none()
                }
            },
            Action::Recorded(Ok(_)) if self.m2.mode.0 == ViewMode::Recent => self.load_views(),
            Action::Recorded(Err(error)) => {
                self.m2.error = Some(error.to_string());
                Task::none()
            }
            Action::Catalog(..)
            | Action::Page(..)
            | Action::Members(..)
            | Action::Recorded(Ok(_)) => Task::none(),
        }
    }

    fn finish_views(&mut self, result: Result<ViewFolders, NetError>) -> Task<Message> {
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                self.m2.catalog_error = Some(error.to_string());
                return Task::none();
            }
        };
        self.m2.catalog_error = None;
        self.m2.catalog_available = true;
        self.m2.folders = result.items;
        if let Some(active) = self.m2.active.as_mut() {
            if let Some(current) = self.m2.folders.iter().find(|folder| folder.id == active.id) {
                *active = current.clone();
            }
            return Task::none();
        }
        if self.m2.select_default {
            let preferred = self.m2.mode.0 != ViewMode::Recent;
            let folder = self
                .m2
                .folders
                .iter()
                .find(|folder| {
                    preferred && folder.role == Some(mc_shared::domain::FolderRole::Inbox)
                })
                .or_else(|| self.m2.folders.first())
                .cloned();
            if let Some(folder) = folder {
                return self.open_view(folder, false);
            }
        }
        Task::none()
    }

    fn finish_view_page(&mut self, append: bool, result: Result<ViewPage, NetError>) {
        self.m2.loading = false;
        match result {
            Ok(page) => {
                if !append {
                    self.m2.rows.clear();
                }
                let mut used: BTreeSet<_> = self.m2.rows.iter().map(row_key).collect();
                self.m2.rows.extend(
                    page.items
                        .into_iter()
                        .filter(|row| used.insert(row_key(row))),
                );
                self.m2.cursor = page
                    .next_cursor
                    .filter(|cursor| self.m2.cursor.as_ref() != Some(cursor));
            }
            Err(error) => self.m2.error = Some(error.to_string()),
        }
    }

    fn toggle_members(&mut self, id: String) -> Task<Message> {
        if self.m2.expanded.remove(&id).is_some() {
            return Task::none();
        }
        let (Some(client), Some(active)) = (self.client.clone(), &self.m2.active) else {
            return Task::none();
        };
        let path = format!(
            "/api/threads/{}?viewId={}&{}",
            path_segment(&id),
            path_segment(&active.id),
            self.filter_path(None)
        );
        self.m2.expanded.insert(id.clone(), None);
        let epoch = self.m2.epoch;
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Views(Action::Members(epoch, id.clone(), result))
        })
    }

    fn set_thread_ignored(&mut self, id: String, ignored: bool) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        if !self.m2.pending_ignores.insert(id.clone()) {
            return Task::none();
        }
        let path = format!("/api/threads/{}", path_segment(&id));
        Task::perform(
            async move { client.patch_json(&path, &UpdateIgnored { ignored }).await },
            |result| Message::Views(Action::Ignored(result)),
        )
    }
}

fn row_key(row: &ViewRow) -> (bool, String) {
    match row {
        ViewRow::Message { message } => (false, message.id.clone()),
        ViewRow::Thread { id, .. } => (true, id.clone()),
    }
}
