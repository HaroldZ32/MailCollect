//! Global search through the additive Rust HTTP contract.

use iced::Task;
use mc_shared::api::{AccountView, SyncRequest, SyncResponse, m2_folders::FolderView};
use mc_shared::search::{GlobalSearchQuery, GlobalSearchResponse, SearchSource};
use serde::Deserialize;

use crate::net::{ApiClient, NetError, path_segment};

mod folders;
mod view;

#[derive(Debug, Clone, Copy)]
pub enum Field {
    Query,
    From,
    To,
}

#[derive(Debug, Clone, Copy)]
pub enum Facet {
    Account,
    Folder,
    Person,
    Date,
}

#[derive(Debug, Clone)]
pub enum Message {
    Edit(Field, String),
    Select(Facet, String, String),
    Source(SearchSource),
    Sync,
    SyncQueued(String, Result<SyncResponse, NetError>),
    Submit,
    Reset,
    More,
    Open(String, bool),
    Accounts(Result<Vec<AccountView>, NetError>),
    Folders(String, Result<Vec<FolderView>, NetError>),
    Finished(u64, bool, Box<Result<GlobalSearchResponse, NetError>>),
}

pub struct SearchPage {
    client: Option<ApiClient>,
    query: GlobalSearchQuery,
    applied: GlobalSearchQuery,
    page: Option<GlobalSearchResponse>,
    accounts: Vec<AccountView>,
    folder_choices: Vec<FolderView>,
    folder_label: Option<String>,
    accounts_error: Option<String>,
    sync_notice: Option<String>,
    error: Option<String>,
    generation: u64,
    pending: bool,
}

impl SearchPage {
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            query: GlobalSearchQuery::default(),
            applied: GlobalSearchQuery::default(),
            page: None,
            accounts: Vec::new(),
            folder_choices: Vec::new(),
            folder_label: None,
            accounts_error: None,
            sync_notice: None,
            error: None,
            generation: 0,
            pending: false,
        }
    }

    pub fn mount(&mut self) -> Task<Message> {
        if self.page.is_some() || self.pending {
            return Task::none();
        }
        self.load()
    }

    pub fn load(&mut self) -> Task<Message> {
        let accounts = match self.client.clone() {
            Some(client) => Task::perform(load_accounts(client), Message::Accounts),
            None => Task::none(),
        };
        Task::batch([accounts, self.load_folder_choices(), self.fetch(false)])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Edit(field, value) => {
                let target = match field {
                    Field::Query => &mut self.query.q,
                    Field::From => &mut self.query.from_date,
                    Field::To => &mut self.query.to_date,
                };
                *target = supplied(value);
            }
            Message::Select(facet, value, label) => {
                let value = supplied(value);
                match facet {
                    Facet::Account => {
                        self.sync_notice = None;
                        self.query.account_id = value;
                        if self.query.account_id.is_none() {
                            self.query.source = None;
                        }
                        self.query.folder_id = None;
                        self.folder_label = None;
                        self.folder_choices.clear();
                        return Task::batch([self.load_folder_choices(), self.fetch(false)]);
                    }
                    Facet::Folder => {
                        self.folder_label = value.as_ref().map(|_| label);
                        self.query.folder_id = value;
                    }
                    Facet::Person => self.query.person = value,
                    Facet::Date => {
                        self.query.from_date.clone_from(&value);
                        self.query.to_date = value;
                    }
                }
                return self.fetch(false);
            }
            Message::Source(source) => {
                self.query.source = (source == SearchSource::Server).then_some(source);
                return self.fetch(false);
            }
            Message::Sync => return self.sync(),
            Message::SyncQueued(account, result) => {
                if self.query.account_id.as_deref() == Some(&account) {
                    self.sync_notice = Some(match result {
                        Ok(_) => "已开始同步，完成后可刷新搜索".to_owned(),
                        Err(_) => "无法开始同步，请检查邮箱连接".to_owned(),
                    });
                }
            }
            Message::Submit => return self.fetch(false),
            Message::More => return self.fetch(true),
            Message::Reset => {
                self.folder_label = None;
                self.folder_choices.clear();
                self.sync_notice = None;
                self.query = GlobalSearchQuery::default();
                return self.fetch(false);
            }
            Message::Open(..) => {}
            Message::Accounts(result) => match result {
                Ok(accounts) => {
                    self.accounts = accounts;
                    self.accounts_error = None;
                }
                Err(error) => self.accounts_error = Some(crate::net::redact(error.user_message())),
            },
            Message::Folders(account, result) => self.accept_folders(&account, result),
            Message::Finished(generation, append, response) => {
                if generation == self.generation {
                    self.pending = false;
                    match *response {
                        Ok(mut response) => {
                            if append
                                && let Some(previous) = self.page.as_mut()
                                && previous.source == response.source
                                && previous.fallback == response.fallback
                            {
                                let seen: std::collections::HashSet<_> =
                                    previous.items.iter().map(|item| item.id.as_str()).collect();
                                response
                                    .items
                                    .retain(|item| !seen.contains(item.id.as_str()));
                                previous.items.append(&mut response.items);
                                response.items = std::mem::take(&mut previous.items);
                            }
                            self.page = Some(response);
                        }
                        Err(error) => self.error = Some(crate::net::redact(error.user_message())),
                    }
                }
            }
        }
        Task::none()
    }

    fn fetch(&mut self, append: bool) -> Task<Message> {
        if self.query.source == Some(SearchSource::Server)
            && self
                .query
                .q
                .as_deref()
                .is_none_or(|query| query.trim().is_empty() || query.trim().len() > 256)
        {
            self.generation = self.generation.wrapping_add(1);
            self.pending = false;
            self.error = Some("请输入 1 至 256 字节的搜索词".to_owned());
            return Task::none();
        }
        let Some(client) = self.client.clone() else {
            self.error = Some("离线时无法执行新搜索".to_owned());
            return Task::none();
        };
        let cursor = if append {
            if self.pending || self.query != self.applied {
                return Task::none();
            }
            let Some(cursor) = self.page.as_ref().and_then(|page| page.next_cursor.clone()) else {
                return Task::none();
            };
            Some(cursor)
        } else {
            self.applied.clone_from(&self.query);
            // Keep existing facet choices while loading a newly selected scope.
            if let Some(page) = &mut self.page {
                page.items.clear();
                page.next_cursor = None;
            }
            None
        };
        self.pending = true;
        self.error = None;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let path = search_path(&self.applied, cursor.as_deref());
        Task::perform(
            async move { client.get_json(&path).await },
            move |response| Message::Finished(generation, append, Box::new(response)),
        )
    }

    fn sync(&mut self) -> Task<Message> {
        let (Some(client), Some(account)) = (self.client.clone(), self.query.account_id.clone())
        else {
            return Task::none();
        };
        let body = SyncRequest {
            account_id: account.clone(),
            full: None,
        };
        Task::perform(
            async move { client.post_json("/api/sync", &body).await },
            move |result| Message::SyncQueued(account.clone(), result),
        )
    }

    fn can_page(&self) -> bool {
        !self.pending
            && self.query == self.applied
            && self
                .page
                .as_ref()
                .is_some_and(|page| page.next_cursor.is_some())
    }
}

fn supplied(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn search_path(query: &GlobalSearchQuery, cursor: Option<&str>) -> String {
    let mut args = vec!["limit=25".to_owned()];
    if query.source == Some(SearchSource::Server) {
        args.push("source=server".to_owned());
    }
    for (key, value) in [
        ("q", query.q.as_deref()),
        ("accountId", query.account_id.as_deref()),
        ("folderId", query.folder_id.as_deref()),
        ("person", query.person.as_deref()),
        ("fromDate", query.from_date.as_deref()),
        ("toDate", query.to_date.as_deref()),
        ("cursor", cursor),
    ] {
        if let Some(value) = value {
            args.push(format!("{key}={}", path_segment(value)));
        }
    }
    format!("/api/search?{}", args.join("&"))
}

#[derive(Deserialize)]
struct Accounts {
    items: Vec<AccountView>,
}

async fn load_accounts(client: ApiClient) -> Result<Vec<AccountView>, NetError> {
    let response: Accounts = client.get_json("/api/accounts").await?;
    Ok(response.items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_path_keeps_literal_query_and_opaque_filters() {
        let query = GlobalSearchQuery {
            q: Some("项 %_".to_owned()),
            account_id: Some("a&b".to_owned()),
            folder_id: Some("f+x".to_owned()),
            person: Some("fixture@example.test".to_owned()),
            from_date: Some("2026-03-08".to_owned()),
            to_date: Some("2026-03-09".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            search_path(&query, Some("a|b")),
            "/api/search?limit=25&q=%E9%A1%B9%20%25_&accountId=a%26b&folderId=f%2Bx&person=fixture%40example.test&fromDate=2026-03-08&toDate=2026-03-09&cursor=a%7Cb"
        );
    }
}
