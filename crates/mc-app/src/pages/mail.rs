//! Live mailbox filters, cursor pagination, and reader integration.

mod folder_controls;
mod invites;
mod views;

use views::account_color;
pub mod eml;

use crate::themes::render::{text, text_input};
use std::collections::{HashMap, HashSet, VecDeque};

use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, text::Wrapping,
};
use iced::{Element, Length, Task};
use mc_shared::api::{
    AccountSyncState, AccountView, CategoryListResponse, MessageListItem, MessageListQuery,
    MessageListResponse, UpdateMessageInput,
    m2_folders::{FolderDetails, FolderView},
};
use mc_shared::domain::{Category, FolderRole, SyncPhase};
use mc_shared::events::ServerEvent;
use serde::Deserialize;

use crate::components::virtual_list::{VirtualListState, virtual_list};
use crate::net::{ApiClient, NetError, path_segment};
use crate::pages::reader::{self, ComposeRequest, Reader};
use crate::theme::{self, Severity};

const PAGE_SIZE: u32 = 100;
const ROW_HEIGHT: f32 = 56.0;

pub fn search_id() -> iced::widget::Id {
    iced::widget::Id::new("mailbox-search")
}

#[derive(Debug, Clone)]
pub enum MailboxEvent {
    OpenInbox,
    OpenReader,
    Compose(ComposeRequest),
    Print { id: String, subject: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountChoice {
    id: Option<String>,
    label: String,
}

impl std::fmt::Display for AccountChoice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.label)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReadReceipt {
    ok: bool,
    warning: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProfileAddresses {
    profile: Option<mc_shared::domain::UserProfile>,
}
mod extensions;
pub(super) mod junk;

#[derive(Debug, Clone)]
pub enum Message {
    Refresh,
    Extension(extensions::Action),
    Account(AccountChoice),
    Folder(Option<String>),
    SearchInput(String),
    Search,
    UnreadOnly(bool),
    Category(String, bool),
    Scroll(u64, scrollable::Viewport),
    More,
    Open(String, bool),
    Accounts(u64, Result<Vec<AccountView>, NetError>),
    Categories(u64, Result<CategoryListResponse, NetError>),
    Folders(u64, Result<FolderDetails, NetError>),
    FolderControl(folder_controls::Action),
    Views(views::Action),
    Profile(u64, Result<ProfileAddresses, NetError>),
    Page(u64, Result<MessageListResponse, NetError>),
    SetRead(String, bool),
    ReadChanged(String, bool, Result<ReadReceipt, NetError>),
    Junk(junk::Action),
    JunkFinished(junk::Action, Result<junk::Receipt, NetError>),
    Reader(reader::Message),
    Invites(Box<invites::Event>),
    Eml(eml::Message),
}

/// Rows stay in server order and share a single virtual scroll window.
pub struct Mailbox {
    client: Option<ApiClient>,
    online: bool,
    accounts: Vec<AccountView>,
    categories: Vec<Category>,
    folders: Vec<FolderView>,
    folder_controls: folder_controls::Controls,
    m2: views::Views,
    profile_emails: Vec<String>,
    folder_session: u64,
    filters: MessageListQuery,
    search_input: String,
    rows: Vec<MessageListItem>,
    row_ids: HashSet<String>,
    cursor: Option<String>,
    scroll: VirtualListState,
    page_revision: u64,
    folders_revision: u64,
    accounts_revision: u64,
    metadata_revision: u64,
    loading: bool,
    replacing: bool,
    stale: bool,
    list_error: Option<String>,
    accounts_error: Option<String>,
    categories_error: Option<String>,
    folder_error: Option<String>,
    read_pending: HashSet<String>,
    junk_pending: HashSet<String>,
    reads_during_page: HashMap<String, bool>,
    read_notice: Option<(String, (Severity, String))>,
    reader: Reader,
    invites: invites::Invites,
    notification_open: bool,
    eml: eml::Eml,
    extensions: extensions::State,
    events: VecDeque<MailboxEvent>,
}

impl Mailbox {
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            online: client.is_some(),
            client,
            accounts: Vec::new(),
            categories: Vec::new(),
            folders: Vec::new(),
            folder_controls: folder_controls::Controls::default(),
            m2: views::Views::default(),
            profile_emails: Vec::new(),
            folder_session: 0,
            filters: MessageListQuery::default(),
            search_input: String::new(),
            rows: Vec::new(),
            row_ids: HashSet::new(),
            cursor: None,
            scroll: VirtualListState::new(),
            page_revision: 0,
            folders_revision: 0,
            accounts_revision: 0,
            metadata_revision: 0,
            loading: false,
            replacing: false,
            stale: false,
            list_error: None,
            accounts_error: None,
            categories_error: None,
            folder_error: None,
            read_pending: HashSet::new(),
            junk_pending: HashSet::new(),
            reads_during_page: HashMap::new(),
            read_notice: None,
            reader: Reader::default(),
            invites: invites::Invites::default(),
            notification_open: false,
            eml: eml::Eml::default(),
            extensions: extensions::State::default(),
            events: VecDeque::new(),
        }
    }

    pub fn load(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.metadata_revision += 1;
        let revision = self.metadata_revision;
        Task::batch([
            self.load_accounts(),
            self.extension_hooks(),
            Task::perform(fetch_categories(client.clone()), move |result| {
                Message::Categories(revision, result)
            }),
            Task::perform(
                async move { client.get_json("/api/profile").await },
                move |result| Message::Profile(revision, result),
            ),
            self.load_folders(),
            self.load_views(),
            self.load_view_preferences(),
            self.refresh_page(),
        ])
    }

    /// Reset the virtual window when iced remounts the list on page entry.
    pub fn reset_scroll(&mut self) {
        self.scroll.reset();
    }

    pub fn set_online(&mut self, online: bool) {
        self.online = online;
        if !online {
            drop(self.reader.set_remote_active(false, None));
        }
    }

    pub fn remote_view(&mut self, active: bool) -> Task<Message> {
        self.reader
            .set_remote_active(active && self.online, self.client.clone())
            .map(Message::Reader)
    }

    pub fn next_print(&mut self) -> Option<(String, String)> {
        if !matches!(self.events.front(), Some(MailboxEvent::Print { .. })) {
            return None;
        }
        match self.events.pop_front()? {
            MailboxEvent::Print { id, subject } => Some((id, subject)),
            _ => None,
        }
    }

    pub fn next_event(&mut self) -> Option<MailboxEvent> {
        self.events.pop_front()
    }

    pub fn open(&mut self, id: String, local: bool) -> Task<Message> {
        self.notification_open = false;
        self.events.push_back(MailboxEvent::OpenReader);
        let reader = self
            .reader
            .open(id, self.client.clone(), local)
            .map(Message::Reader);
        Task::batch([reader, self.load_invites(true)])
    }

    pub fn open_notification(&mut self, target: crate::notifications::Target) -> Task<Message> {
        self.filters = MessageListQuery {
            account_id: Some(target.account_id),
            ..MessageListQuery::default()
        };
        self.search_input.clear();
        self.folders.clear();
        self.events.clear();
        let reader = self.open(target.message_id, false);
        self.notification_open = true;
        Task::batch([reader, self.load_folders(), self.reload_page()])
    }

    pub fn refresh_badges(&mut self) -> Task<Message> {
        Task::batch([self.load_accounts(), self.load_folders()])
    }

    pub fn on_server_event(&mut self, event: &ServerEvent) -> Task<Message> {
        match event {
            ServerEvent::AccountSync(_) => self.load_accounts(),
            ServerEvent::InviteChanged { .. } => self.load_invites(false),
            ServerEvent::Resync(_) => Task::batch([
                self.load(),
                self.load_invites(false),
                self.reader
                    .refresh_remote(self.client.clone())
                    .map(Message::Reader),
            ]),
            ServerEvent::RemoteContentChanged { revision } => self
                .reader
                .remote_revision_changed(self.client.clone(), revision.clone())
                .map(Message::Reader),
            ServerEvent::Email(event) if self.matches_account(&event.account_id) => {
                self.stale = true;
                Task::none()
            }
            ServerEvent::Classification(event) => {
                self.reader
                    .set_categories(&event.email_id, &event.category_ids);
                if self.matches_account(&event.account_id) {
                    self.stale |= self.filters.category_ids.is_some();
                    if let Some(item) = self.rows.iter_mut().find(|item| item.id == event.email_id)
                    {
                        item.category_ids.clone_from(&event.category_ids);
                    }
                }
                Task::none()
            }
            ServerEvent::Sync(progress)
                if matches!(
                    progress.phase,
                    SyncPhase::Connect | SyncPhase::Error | SyncPhase::Done
                ) =>
            {
                let accounts = self.load_accounts();
                if progress.phase != SyncPhase::Done || !self.matches_account(&progress.account_id)
                {
                    return accounts;
                }
                Task::batch([
                    accounts,
                    self.load_folders(),
                    self.load_views(),
                    self.refresh_page(),
                ])
            }
            _ => Task::none(),
        }
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Refresh => self.load(),
            Message::Extension(action) => self.update_extension(action),
            Message::Account(account) => {
                if self.filters.account_id == account.id {
                    return Task::none();
                }
                self.filters.account_id = account.id;
                self.eml.clear_selection();
                self.filters.folder = None;
                self.folders.clear();
                self.reset_folder_controls();
                self.reset_views(true);
                Task::batch([self.load_folders(), self.load_views(), self.reload_page()])
            }
            Message::Folder(folder) => self.open_native_folder(folder),
            Message::FolderControl(action) => self.update_folder_controls(action),
            Message::Views(action) => self.update_views(action),
            Message::Profile(revision, result) => {
                if revision == self.metadata_revision
                    && let Ok(response) = result
                {
                    self.profile_emails = response
                        .profile
                        .map_or_else(Vec::new, |profile| profile.emails);
                }
                Task::none()
            }
            Message::SearchInput(input) => {
                self.search_input = input;
                if self.search_input.is_empty() && self.filters.search.take().is_some() {
                    return self.reload_page();
                }
                Task::none()
            }
            Message::Search => {
                let query = self.search_input.trim();
                self.filters.search = (!query.is_empty()).then(|| query.to_owned());
                self.reload_page()
            }
            Message::UnreadOnly(unread) => {
                self.filters.unread_only = unread.then_some(true);
                self.reload_page()
            }
            Message::Category(id, selected) => {
                let mut categories = self.filters.category_ids.take().unwrap_or_default();
                categories.retain(|category| *category != id);
                if selected {
                    categories.push(id);
                }
                self.filters.category_ids = (!categories.is_empty()).then_some(categories);
                self.reload_page()
            }
            Message::Scroll(revision, viewport) if revision == self.page_revision => {
                let offset = viewport.absolute_offset().y;
                self.scroll.scroll_to(offset);
                if self.list_error.is_none()
                    && offset + viewport.bounds().height + ROW_HEIGHT * 5.0
                        >= viewport.content_bounds().height
                {
                    return self.more();
                }
                Task::none()
            }
            Message::More => self.more(),
            Message::Open(id, local) => self.open(id, local),
            Message::SetRead(id, read) => self.set_read(id, read),
            Message::ReadChanged(id, read, result) => self.finish_read(&id, read, result),
            Message::Junk(action) => self.begin_junk(action),
            Message::JunkFinished(action, result) => self.finish_junk(action, result),
            Message::Reader(message) => self.update_reader(message),
            Message::Invites(event) => self.update_invites(*event),
            Message::Eml(message) => {
                let imported = matches!(&message, eml::Message::Imported(Ok(_)));
                let task = self
                    .eml
                    .update(
                        message,
                        self.online.then(|| self.client.clone()).flatten(),
                        self.filters.account_id.as_deref(),
                    )
                    .map(Message::Eml);
                if imported {
                    Task::batch([
                        task,
                        self.load_folders(),
                        self.load_views(),
                        self.refresh_page(),
                    ])
                } else {
                    task
                }
            }
            Message::Accounts(revision, result) if revision == self.accounts_revision => {
                self.handle_accounts(result)
            }
            Message::Categories(revision, result) if revision == self.metadata_revision => {
                self.categories_error = None;
                match result {
                    Ok(response) => self.categories = response.items,
                    Err(error) => self.categories_error = Some(error.to_string()),
                }
                Task::none()
            }
            Message::Folders(revision, result) if revision == self.folders_revision => {
                self.folder_error = None;
                match result {
                    Ok(response) => return self.finish_folder_list(response.items),
                    Err(error) => self.folder_error = Some(error.to_string()),
                }
                Task::none()
            }
            Message::Page(revision, result) if revision == self.page_revision => {
                self.finish_page(result);
                self.refresh_extension_columns()
            }
            Message::Scroll(..)
            | Message::Accounts(..)
            | Message::Categories(..)
            | Message::Folders(..)
            | Message::Page(..) => Task::none(),
        }
    }

    fn is_broadcast(&self, categories: &[String]) -> bool {
        self.categories
            .iter()
            .any(|category| category.broadcast && categories.contains(&category.id))
    }

    fn matches_account(&self, account_id: &str) -> bool {
        self.filters
            .account_id
            .as_deref()
            .is_none_or(|id| id == account_id)
    }

    fn handle_accounts(&mut self, result: Result<Vec<AccountView>, NetError>) -> Task<Message> {
        self.accounts_error = None;
        match result {
            Ok(accounts) => {
                self.accounts = accounts;
                if let Some(id) = &self.filters.account_id
                    && !self.accounts.iter().any(|account| &account.id == id)
                {
                    self.filters.account_id = None;
                    self.filters.folder = None;
                    self.folders.clear();
                    self.reset_folder_controls();
                    return Task::batch([self.load_folders(), self.reload_page()]);
                }
            }
            Err(error) => self.accounts_error = Some(error.to_string()),
        }
        Task::none()
    }

    fn load_accounts(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.accounts_revision = self.accounts_revision.wrapping_add(1);
        let revision = self.accounts_revision;
        Task::perform(fetch_accounts(client), move |result| {
            Message::Accounts(revision, result)
        })
    }

    fn load_folders(&mut self) -> Task<Message> {
        self.folders_revision += 1;
        self.folder_error = None;
        let (Some(client), Some(account)) = (self.client.clone(), &self.filters.account_id) else {
            return Task::none();
        };
        let path = format!("/api/folders?accountId={}&details=1", path_segment(account));
        let revision = self.folders_revision;
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Folders(revision, result)
        })
    }

    fn reload_page(&mut self) -> Task<Message> {
        self.reset_view_selection();
        self.rows.clear();
        self.row_ids.clear();
        self.cursor = None;
        self.refresh_page()
    }

    fn refresh_page(&mut self) -> Task<Message> {
        self.page_revision += 1;
        self.reset_scroll();
        self.stale = false;
        if self.m2.active.is_some() {
            self.fetch_view(false)
        } else {
            self.fetch_page(true)
        }
    }

    fn more(&mut self) -> Task<Message> {
        if self.loading || self.cursor.is_none() {
            return Task::none();
        }
        self.fetch_page(false)
    }

    fn fetch_page(&mut self, replacing: bool) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        let revision = self.page_revision;
        let cursor = if replacing {
            None
        } else {
            self.cursor.as_deref()
        };
        let path = list_path(&self.filters, cursor);
        self.loading = true;
        self.replacing = replacing;
        self.list_error = None;
        self.reads_during_page.clear();
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Page(revision, result)
        })
    }

    fn finish_page(&mut self, result: Result<MessageListResponse, NetError>) {
        self.loading = false;
        let replacing = std::mem::take(&mut self.replacing);
        let reads = std::mem::take(&mut self.reads_during_page);
        match result {
            Ok(response) => {
                if replacing {
                    self.rows.clear();
                    self.row_ids.clear();
                    self.cursor = None;
                }
                let unread_only = self.filters.unread_only == Some(true);
                self.rows
                    .extend(response.items.into_iter().filter_map(|mut item| {
                        if let Some(&read) = reads.get(&item.id) {
                            item.is_read = read;
                        }
                        (!(unread_only && item.is_read) && self.row_ids.insert(item.id.clone()))
                            .then_some(item)
                    }));
                if self.cursor.is_some() && self.cursor == response.next_cursor {
                    self.cursor = None;
                    self.list_error = Some("服务返回了重复的分页游标，请刷新邮件列表。".to_owned());
                } else {
                    self.cursor = response.next_cursor;
                }
            }
            Err(error) => self.list_error = Some(error.to_string()),
        }
    }

    fn update_reader(&mut self, message: reader::Message) -> Task<Message> {
        if self.notification_open && self.reader.is_current_load(&message) {
            self.notification_open = false;
            if matches!(&message, reader::Message::Loaded(_, Err(error)) if error.status() == Some(404))
            {
                self.events.push_back(MailboxEvent::OpenInbox);
                return self.refresh_badges();
            }
        }
        let own_address = self
            .reader
            .account_id()
            .and_then(|id| self.accounts.iter().find(|account| account.id == id))
            .map(|account| account.email.as_str());
        let (task, effect) = self.reader.update(
            message,
            self.client.clone(),
            own_address,
            &self.profile_emails,
        );
        let task = task.map(Message::Reader);
        match effect {
            Some(reader::Effect::Back) => {
                self.reset_scroll();
                self.events.push_back(MailboxEvent::OpenInbox);
            }
            Some(reader::Effect::Print { id, subject }) => {
                self.events.push_back(MailboxEvent::Print { id, subject })
            }
            Some(reader::Effect::Compose(request)) => {
                self.events.push_back(MailboxEvent::Compose(request))
            }
            Some(reader::Effect::Read(id, read)) => {
                return Task::batch([task, self.set_read(id, read)]);
            }
            Some(reader::Effect::Junk(action)) => {
                return Task::batch([task, self.begin_junk(action)]);
            }
            None => {}
        }
        task
    }

    fn set_read(&mut self, id: String, read: bool) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        if !self.read_pending.insert(id.clone()) {
            return Task::none();
        }
        self.read_notice = None;
        let path = message_path(&id);
        Task::perform(
            async move {
                client
                    .patch_json(
                        &path,
                        &UpdateMessageInput {
                            is_read: Some(read),
                        },
                    )
                    .await
            },
            move |result| Message::ReadChanged(id.clone(), read, result),
        )
    }

    fn finish_read(
        &mut self,
        id: &str,
        read: bool,
        result: Result<ReadReceipt, NetError>,
    ) -> Task<Message> {
        self.read_pending.remove(id);
        let receipt = match result {
            Ok(receipt) if receipt.ok => receipt,
            outcome => {
                let label = outcome.err().map_or_else(
                    || "服务未确认已读状态变更。".to_owned(),
                    |error| error.to_string(),
                );
                self.read_notice = Some((id.to_owned(), (Severity::Danger, label)));
                return Task::none();
            }
        };
        if self.loading {
            self.reads_during_page.insert(id.to_owned(), read);
        }
        let detail = self.reader.confirm_read(id, read);
        let location = match self.rows.iter_mut().find(|item| item.id == id) {
            Some(item) if item.is_read != read => {
                item.is_read = read;
                Some((item.account_id.as_str(), item.folder.as_str()))
            }
            Some(_) => None,
            None => detail,
        };
        let refresh_folders = location
            .is_some_and(|(account, _)| self.filters.account_id.as_deref() == Some(account));
        if let Some((account, path)) = location
            && let Some(folder) = self
                .folders
                .iter_mut()
                .find(|item| item.account_id == account && item.path == path)
        {
            folder.unread = if read {
                folder.unread.saturating_sub(1)
            } else {
                folder.unread.saturating_add(1)
            };
        }
        if self.filters.unread_only == Some(true) {
            if read && self.row_ids.remove(id) {
                self.rows.retain(|item| item.id != id);
                let last_row = self.rows.len().saturating_sub(1) as f32 * ROW_HEIGHT;
                self.scroll.scroll_to(self.scroll.offset().min(last_row));
            } else if !read {
                self.stale = true;
            }
        }
        self.read_notice = receipt
            .warning
            .map(|warning| (id.to_owned(), (Severity::Warning, warning)));
        let folders = if refresh_folders {
            self.load_folders()
        } else {
            Task::none()
        };
        Task::batch([folders, self.load_views(), self.fetch_view(false)])
    }
}

impl Mailbox {
    pub fn view(&self) -> Element<'_, Message> {
        let revision = self.page_revision;
        let list = if self.show_views() {
            self.view_inbox()
        } else {
            virtual_list(&self.rows, &self.scroll, ROW_HEIGHT, |_, item| {
                self.message_row(item)
            })
            .on_scroll(move |viewport| Message::Scroll(revision, viewport))
            .empty(self.empty_state())
            .view()
        };
        let mut body = column![
            self.search_bar(),
            self.extension_toolbar(),
            self.eml
                .view(self.filters.account_id.is_some(), self.online)
                .map(Message::Eml),
            list
        ]
        .spacing(8)
        .width(Length::Fill)
        .height(Length::Fill);
        if let Some(error) = self.list_error.as_deref().filter(|_| !self.rows.is_empty()) {
            body = body.push(status(error, Severity::Danger));
        }
        if let Some((_, (severity, message))) = &self.read_notice {
            body = body.push(status(message, *severity));
        }
        if !self.show_views() && self.cursor.is_some() {
            body = body.push(
                button(if self.loading {
                    "加载邮件…"
                } else {
                    "加载更多"
                })
                .style(theme::ghost_button)
                .on_press_maybe((!self.loading).then_some(Message::More)),
            );
        }
        row![self.sidebar(), body]
            .spacing(12)
            .height(Length::Fill)
            .into()
    }

    pub fn reader_view(&self) -> Element<'_, Message> {
        let id = self.reader.id();
        let pending = id.is_some_and(|id| self.read_pending.contains(id));
        let notice = self
            .read_notice
            .as_ref()
            .filter(|(mail, _)| id == Some(mail.as_str()))
            .map(|(_, notice)| notice);
        let broadcast = self.is_broadcast(self.reader.category_ids());
        let reader = self
            .reader
            .view(
                self.online,
                pending,
                notice,
                broadcast,
                id.is_some_and(|id| self.junk_pending.contains(id)),
            )
            .map(Message::Reader);
        column![self.invites_view(), reader]
            .spacing(6)
            .height(Length::Fill)
            .into()
    }

    fn search_bar(&self) -> Element<'_, Message> {
        let mut header = column![
            row![
                text_input("搜索当前文件夹", &self.search_input)
                    .id(search_id())
                    .on_input(Message::SearchInput)
                    .on_submit(Message::Search),
                button("搜索")
                    .style(theme::primary_button)
                    .on_press(Message::Search),
                button(if self.stale {
                    "有变更 · 刷新"
                } else {
                    "刷新"
                })
                .style(theme::ghost_button)
                .on_press(Message::Refresh),
            ]
            .spacing(8)
            .align_y(iced::Center)
        ]
        .spacing(8);
        if !self.online {
            header = header.push(status("离线 · 可查看已经加载的邮件", Severity::Warning));
        }
        header.into()
    }

    fn sidebar(&self) -> Element<'_, Message> {
        let all = AccountChoice {
            id: None,
            label: "所有账号".to_owned(),
        };
        let mut accounts = vec![all.clone()];
        accounts.extend(self.accounts.iter().map(|account| AccountChoice {
            id: Some(account.id.clone()),
            label: if account.label.is_empty() {
                account.email.clone()
            } else {
                account.label.clone()
            },
        }));
        let selected = accounts
            .iter()
            .find(|choice| choice.id == self.filters.account_id)
            .cloned()
            .unwrap_or(all);
        let mut panel =
            column![pick_list(accounts, Some(selected), Message::Account).width(Length::Fill)]
                .spacing(8);
        if let Some(account) = self
            .accounts
            .iter()
            .find(|account| Some(&account.id) == self.filters.account_id.as_ref())
        {
            if let Some(label) = account_sync_label(account, self.online) {
                panel = panel.push(
                    text(label)
                        .size(theme::text_size(14.0))
                        .color(theme::tokens().text_muted),
                );
            }
            if self.online
                && let Some(retry_at) = account
                    .retry_at
                    .as_deref()
                    .and_then(|at| mc_shared::time::parse_instant(at).ok())
            {
                panel = panel.push(
                    text(format!(
                        "{} 重试",
                        jiff::tz::TimeZone::system()
                            .to_datetime(retry_at)
                            .strftime("%H:%M:%S")
                    ))
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_muted),
                );
            }
        }
        if !self.show_views() {
            panel = panel.push(
                checkbox(self.filters.unread_only.unwrap_or(false))
                    .label("只看未读")
                    .on_toggle(Message::UnreadOnly),
            );
        }
        panel = panel
            .push(
                text("文件夹")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_muted),
            )
            .push(self.views_sidebar());
        if !self.show_views()
            && !self
                .folders
                .iter()
                .any(|folder| folder.role == FolderRole::Inbox)
        {
            panel = panel.push(folder_button(
                "收件箱",
                None,
                self.filters.folder.is_none(),
                0,
            ));
        }
        for folder in &self.folders {
            let title = match folder.role {
                FolderRole::Inbox => "收件箱",
                FolderRole::Sent => "已发送",
                FolderRole::Drafts => "草稿",
                FolderRole::Trash => "已删除",
                FolderRole::Archive => "归档",
                FolderRole::Junk => "垃圾邮件",
                FolderRole::Other => folder.name.as_str(),
            };
            let active = self
                .filters
                .folder
                .as_ref()
                .map_or(folder.role == FolderRole::Inbox, |path| {
                    *path == folder.path
                });
            let button = folder_button(title, Some(folder.path.clone()), active, folder.unread);
            panel = panel.push(self.folder_row(folder, button));
        }
        panel = panel.push(self.folder_controls_view());
        if !self.categories.is_empty() {
            panel = panel.push(
                text("分类 · 匹配任一项")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_muted),
            );
            for category in &self.categories {
                let selected = self
                    .filters
                    .category_ids
                    .as_ref()
                    .is_some_and(|ids| ids.contains(&category.id));
                panel = panel.push(
                    checkbox(selected)
                        .label(if category.broadcast {
                            format!("{} · 群发", category.name)
                        } else {
                            category.name.clone()
                        })
                        .on_toggle(|checked| Message::Category(category.id.clone(), checked)),
                );
            }
        }
        for error in [
            &self.accounts_error,
            &self.folder_error,
            &self.categories_error,
        ]
        .into_iter()
        .flatten()
        {
            panel = panel.push(status(error.as_str(), Severity::Danger));
        }
        container(scrollable(panel).height(Length::Fill))
            .padding(12)
            .width(184)
            .style(theme::sunken_style)
            .into()
    }

    fn empty_state(&self) -> Element<'_, Message> {
        let title = if self.loading {
            "正在加载邮件…"
        } else if self.list_error.is_some() {
            "无法加载邮件"
        } else if !self.online {
            "离线 · 暂无已加载的邮件"
        } else {
            "这里没有邮件"
        };
        let mut body = column![text(title).size(theme::text_size(17.0))]
            .spacing(8)
            .align_x(iced::Center);
        if let Some(error) = &self.list_error {
            body = body.push(status(error.as_str(), Severity::Danger));
        }
        body.into()
    }

    fn message_row<'a>(&'a self, item: &'a MessageListItem) -> Element<'a, Message> {
        let sender = item
            .from_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&item.from_email);
        let subject = if item.subject.trim().is_empty() {
            "（无主题）"
        } else {
            item.subject.as_str()
        };
        let selected = self.reader.id() == Some(item.id.as_str());
        let mut labels = row![
            text("●")
                .size(theme::text_size(11.0))
                .color(account_color(&item.account_id)),
            text(sender)
                .size(theme::text_size(13.0))
                .width(Length::Fill)
                .wrapping(Wrapping::None),
            text(date_label(&item.sent_at))
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted)
        ]
        .spacing(8);
        if !item.is_read {
            labels = labels.push(
                text("未读")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().accent),
            );
        }
        if item.has_attachments {
            labels = labels.push(
                text("附件")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_muted),
            );
        }
        if self.is_broadcast(&item.category_ids) {
            labels = labels.push(
                text("群发")
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().iris),
            );
        }
        let preview = row![
            text(subject)
                .width(Length::FillPortion(2))
                .wrapping(Wrapping::None)
                .size(theme::text_size(14.0)),
            text(&item.snippet)
                .width(Length::FillPortion(3))
                .wrapping(Wrapping::None)
                .size(theme::text_size(13.0))
                .color(theme::tokens().text_muted)
        ]
        .spacing(8)
        .clip(true);
        let open = button(column![labels.clip(true), preview].spacing(2))
            .clip(true)
            .height(ROW_HEIGHT)
            .width(Length::Fill)
            .padding([4, 8])
            .style(move |theme, status| theme::nav_item_style(selected, theme, status))
            .on_press(Message::Open(
                item.id.clone(),
                item.source == Some(mc_shared::api::MessageSource::LocalEml),
            ));
        let read = button(if item.is_read {
            "标为未读"
        } else {
            "标为已读"
        })
        .style(theme::ghost_button)
        .on_press_maybe(
            (!self.read_pending.contains(&item.id))
                .then(|| Message::SetRead(item.id.clone(), !item.is_read)),
        );
        self.message_extensions(item, row![open, read])
            .spacing(4)
            .height(ROW_HEIGHT)
            .align_y(iced::Center)
            .into()
    }

    fn message_extensions<'a>(
        &'a self,
        item: &'a MessageListItem,
        mut actions: iced::widget::Row<'a, Message>,
    ) -> iced::widget::Row<'a, Message> {
        if self.extensions_has_cells(&item.id) {
            actions = actions.push(self.extension_cells(&item.id));
        }
        if self.eml.open {
            let id = item.id.clone();
            actions =
                actions.push(checkbox(self.eml.selected(&id)).label("导出").on_toggle(
                    move |select| Message::Eml(eml::Message::Select(id.clone(), select)),
                ));
        }
        if let Some(is_junk) = item.is_junk {
            actions = actions.push(junk::mark_button(
                item.id.clone(),
                is_junk,
                self.junk_pending.contains(&item.id),
            ));
        }
        actions
    }
}

fn account_sync_label(account: &AccountView, online: bool) -> Option<&'static str> {
    let state = if !account.enabled {
        Some(AccountSyncState::Stopped)
    } else if !online {
        Some(AccountSyncState::Offline)
    } else {
        account.sync_state
    };
    match state {
        Some(AccountSyncState::Syncing) => Some("收信中"),
        Some(AccountSyncState::Offline) => Some("邮箱离线"),
        Some(AccountSyncState::Stopped) => Some("收信已停止"),
        Some(AccountSyncState::Idle) | None => None,
    }
}

fn folder_button(
    label: &str,
    path: Option<String>,
    active: bool,
    unread: u32,
) -> Element<'_, Message> {
    let mut content = row![
        text(label)
            .size(theme::text_size(13.0))
            .wrapping(Wrapping::None)
            .width(Length::Fill)
    ]
    .spacing(4)
    .align_y(iced::Center)
    .clip(true);
    if unread > 0 {
        content = content.push(
            container(text(unread.to_string()).size(theme::text_size(11.0)))
                .padding([2, 6])
                .style(|theme| theme::badge_style(Severity::Info, theme)),
        );
    }
    button(content)
        .width(Length::Fill)
        .on_press(Message::Folder(path))
        .style(move |theme, status| theme::nav_item_style(active, theme, status))
        .into()
}

pub(super) fn status<'a, M: 'a>(label: &'a str, severity: Severity) -> Element<'a, M> {
    container(text(label).size(theme::text_size(13.0)))
        .padding([6, 8])
        .style(move |theme| theme::badge_style(severity, theme))
        .into()
}

fn date_label(stamp: &str) -> String {
    mc_shared::time::parse_instant(stamp).map_or_else(
        |_| stamp.to_owned(),
        |date| {
            jiff::tz::TimeZone::system()
                .to_datetime(date)
                .strftime("%m-%d %H:%M")
                .to_string()
        },
    )
}

pub(super) fn message_path(id: &str) -> String {
    format!("/api/messages/{}", path_segment(id))
}

fn list_path(filters: &MessageListQuery, cursor: Option<&str>) -> String {
    let mut query = vec![format!("limit={PAGE_SIZE}")];
    for (key, value) in [
        ("accountId", filters.account_id.as_deref()),
        ("folder", filters.folder.as_deref()),
        ("search", filters.search.as_deref()),
        ("cursor", cursor),
    ] {
        if let Some(value) = value {
            query.push(format!("{key}={}", path_segment(value)));
        }
    }
    if let Some(ids) = &filters.category_ids {
        query.extend(
            ids.iter()
                .map(|id| format!("categoryIds={}", path_segment(id))),
        );
    }
    if filters.unread_only == Some(true) {
        query.push("unreadOnly=1".to_owned());
    }
    format!("/api/messages?{}", query.join("&"))
}

#[derive(Deserialize)]
struct AccountsResponse {
    items: Vec<AccountView>,
}

async fn fetch_categories(client: ApiClient) -> Result<CategoryListResponse, NetError> {
    client.get_json("/api/categories").await
}

async fn fetch_accounts(client: ApiClient) -> Result<Vec<AccountView>, NetError> {
    let response: AccountsResponse = client.get_json("/api/accounts").await?;
    Ok(response.items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: impl Into<String>) -> MessageListItem {
        MessageListItem {
            source: None,
            id: id.into(),
            account_id: "acct".to_owned(),
            folder: "INBOX".to_owned(),
            from_name: None,
            from_email: "mail@example.invalid".to_owned(),
            subject: "验证邮件".to_owned(),
            snippet: String::new(),
            sent_at: "2026-11-12T00:00:00Z".to_owned(),
            is_read: false,
            is_junk: None,
            is_starred: None,
            has_attachments: false,
            category_ids: Vec::new(),
        }
    }

    #[test]
    fn notification_opens_its_account_and_missing_mail_returns_to_that_inbox() {
        let mut mailbox = Mailbox::new(None);
        mailbox.filters.search = Some("previous search".into());
        drop(mailbox.open_notification(crate::notifications::Target {
            account_id: "notify-account".into(),
            message_id: "removed-mail".into(),
        }));
        assert_eq!(
            mailbox.filters.account_id.as_deref(),
            Some("notify-account")
        );
        assert!(mailbox.filters.search.is_none());
        assert!(matches!(
            mailbox.next_event(),
            Some(MailboxEvent::OpenReader)
        ));
        let missing = NetError::Api {
            status: 404,
            code: Some(mc_shared::error::ApiErrorCode::NotFound),
            message: "missing".into(),
        };
        drop(mailbox.update(Message::Reader(reader::Message::Loaded(
            0,
            Err(missing.clone()),
        ))));
        assert!(mailbox.next_event().is_none());
        drop(mailbox.update(Message::Reader(reader::Message::Loaded(1, Err(missing)))));
        assert!(matches!(
            mailbox.next_event(),
            Some(MailboxEvent::OpenInbox)
        ));
        assert_eq!(
            mailbox.filters.account_id.as_deref(),
            Some("notify-account")
        );
    }

    #[test]
    fn filters_and_opaque_cursor_use_frozen_query_names_and_encoding() {
        let query = MessageListQuery {
            account_id: Some("acct+1".to_owned()),
            folder: Some("Folder/2026".to_owned()),
            search: Some("中 %_".to_owned()),
            unread_only: Some(true),
            category_ids: Some(vec!["a".to_owned(), "b&c".to_owned()]),
            ..MessageListQuery::default()
        };
        assert_eq!(
            list_path(&query, Some("a=b/+")),
            "/api/messages?limit=100&accountId=acct%2B1&folder=Folder%2F2026&search=%E4%B8%AD%20%25_&cursor=a%3Db%2F%2B&categoryIds=a&categoryIds=b%26c&unreadOnly=1"
        );
    }

    #[test]
    fn cursor_pages_keep_server_order_and_virtualize_ten_thousand_rows() {
        let mut mailbox = Mailbox::new(None);
        for page in 0..100 {
            let offset = page * PAGE_SIZE;
            let mut items: Vec<_> = (offset..offset + PAGE_SIZE)
                .map(|index| row(index.to_string()))
                .collect();
            if page > 0 {
                items.insert(0, row((offset - 1).to_string()));
            }
            let next_cursor = (page < 99).then(|| format!("page-{}", page + 1));
            mailbox.finish_page(Ok(MessageListResponse { items, next_cursor }));
        }
        assert_eq!(mailbox.rows.len(), 10_000);
        assert_eq!(mailbox.rows.first().map(|item| item.id.as_str()), Some("0"));
        assert_eq!(
            mailbox.rows.last().map(|item| item.id.as_str()),
            Some("9999")
        );
        assert!(mailbox.cursor.is_none());
        let range = crate::components::virtual_list::visible_range(
            400_000.0,
            600.0,
            ROW_HEIGHT,
            mailbox.rows.len(),
            4,
        );
        assert!(range.start > 7000 && range.len() <= 22, "{range:?}");
    }

    #[test]
    fn old_list_result_cannot_replace_current_filter_and_confirmed_read() {
        let mut mailbox = Mailbox::new(None);
        mailbox.page_revision = 2;
        mailbox.loading = true;
        mailbox.filters.unread_only = Some(true);
        drop(mailbox.update(Message::Page(
            1,
            Ok(MessageListResponse {
                items: vec![row("stale")],
                next_cursor: None,
            }),
        )));
        assert!(mailbox.loading && mailbox.rows.is_empty());
        drop(mailbox.finish_read(
            "read",
            true,
            Ok(ReadReceipt {
                ok: true,
                warning: None,
            }),
        ));
        drop(mailbox.update(Message::Page(
            2,
            Ok(MessageListResponse {
                items: vec![row("read"), row("unread")],
                next_cursor: None,
            }),
        )));
        assert_eq!(mailbox.rows, [row("unread")]);
    }

    #[test]
    fn failed_refresh_and_failed_read_keep_confirmed_state_and_cached_rows() {
        let mut mailbox = Mailbox::new(None);
        mailbox.finish_page(Ok(MessageListResponse {
            items: vec![row("cached")],
            next_cursor: Some("next".to_owned()),
        }));
        mailbox.replacing = true;
        let error = NetError::Transport {
            message: "offline".to_owned(),
        };
        mailbox.finish_page(Err(error.clone()));
        drop(mailbox.finish_read("cached", true, Err(error)));
        assert_eq!(mailbox.rows, [row("cached")]);
        assert_eq!(mailbox.cursor.as_deref(), Some("next"));
        assert!(mailbox.list_error.is_some());
    }
}
