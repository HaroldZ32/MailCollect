//! Theme requests and selection state shared by the settings page and shell.

use iced::Task;
use mc_shared::themes::{
    ActivateTheme, ActiveTheme, DEFAULT_ID, DeleteTheme, ThemeResponse, ThemeSummary, ThemeView,
    ThemesResponse,
};

use super::{
    panel::{Browser, Listing},
    render::Resolved,
};
use crate::net::{ApiClient, NetError, path_segment};

const PATH: &str = "/api/themes";

#[derive(Clone, Debug)]
pub enum Message {
    Refresh,
    Loaded(u64, Result<Box<(ThemesResponse, ThemeView)>, NetError>),
    Preview(ThemeSummary),
    Previewed(u64, Result<Box<ThemeView>, NetError>),
    Browse,
    BrowsePath(String),
    OpenDirectory(String),
    Directory(u64, Result<Listing, String>),
    CancelBrowse,
    Import(String),
    Imported(Result<Box<ThemeView>, String>),
    Apply,
    Reset,
    RequestRemove,
    CancelRemove,
    Remove,
    Changed(Result<String, NetError>),
}

#[derive(Default)]
pub struct Session {
    pub(super) catalog: Option<ThemesResponse>,
    active: Option<Resolved>,
    pub(super) preview: Option<Box<ThemeView>>,
    pub(super) browser: Option<Browser>,
    pub(super) removing: bool,
    pub(super) busy: bool,
    pub(super) problem: Option<String>,
    revision: u64,
    preview_revision: u64,
    browser_revision: u64,
}

impl Session {
    pub fn resolved(&self) -> Resolved {
        self.active.unwrap_or(Resolved::DEFAULT)
    }

    pub fn refresh(&mut self, client: Option<ApiClient>) -> Task<Message> {
        let Some(client) = client else {
            return Task::none();
        };
        self.revision += 1;
        let revision = self.revision;
        Task::perform(
            async move {
                let catalog: ThemesResponse = client.get_json(PATH).await?;
                let active = detail(&client, &catalog.active_id).await?;
                Ok(Box::new((catalog, active)))
            },
            move |result| Message::Loaded(revision, result),
        )
    }

    pub fn update(&mut self, message: Message, client: Option<ApiClient>) -> Task<Message> {
        match message {
            Message::Refresh => return self.refresh(client),
            Message::Loaded(revision, result) if revision == self.revision => match result {
                Ok(result) => {
                    let (catalog, active) = *result;
                    self.active = Some(Resolved::new(&active.manifest));
                    if let Some(preview) = &self.preview
                        && !catalog
                            .items
                            .iter()
                            .any(|item| item.id == preview.manifest.id)
                    {
                        self.preview = None;
                        self.removing = false;
                    }
                    self.catalog = Some(catalog);
                }
                Err(error) => self.problem = Some(error.to_string()),
            },
            Message::Preview(item) if !self.busy => {
                let Some(client) = client else {
                    return Task::none();
                };
                self.problem = None;
                self.removing = false;
                self.preview_revision += 1;
                let revision = self.preview_revision;
                return Task::perform(
                    async move { detail(&client, &item.id).await.map(Box::new) },
                    move |result| Message::Previewed(revision, result),
                );
            }
            Message::Previewed(revision, result) if revision == self.preview_revision => {
                match result {
                    Ok(value) => self.preview = Some(value),
                    Err(error) => self.problem = Some(error.to_string()),
                }
            }
            Message::Browse if !self.busy => {
                self.problem = None;
                let start = home();
                self.browser = Some(Browser {
                    path: start.clone(),
                    ..Browser::default()
                });
                return self.open_directory(start);
            }
            Message::BrowsePath(path) => {
                if let Some(browser) = &mut self.browser {
                    browser.path = path;
                }
            }
            Message::OpenDirectory(path) => return self.open_directory(path),
            Message::Directory(revision, result) if revision == self.browser_revision => {
                if let Some(browser) = &mut self.browser {
                    browser.loading = false;
                    match result {
                        Ok(listing) => {
                            browser.path.clone_from(&listing.path);
                            browser.listing = Some(listing);
                        }
                        Err(error) => self.problem = Some(error),
                    }
                }
            }
            Message::CancelBrowse => self.browser = None,
            Message::Import(path) if !self.busy && self.browser.is_some() => {
                let Some(client) = client else {
                    return Task::none();
                };
                self.busy = true;
                self.problem = None;
                return Task::perform(
                    async move {
                        let bytes = super::panel::read_manifest(path).await?;
                        client
                            .post_raw_json::<ThemeResponse>(PATH, bytes)
                            .await
                            .map(|response| Box::new(response.theme))
                            .map_err(|error| error.to_string())
                    },
                    Message::Imported,
                );
            }
            Message::Imported(result) => {
                self.busy = false;
                match result {
                    Ok(theme) => {
                        self.browser = None;
                        self.preview_revision += 1;
                        self.preview = Some(theme);
                        return self.refresh(client);
                    }
                    Err(error) => self.problem = Some(error),
                }
            }
            Message::Apply if !self.busy => {
                if let Some(theme) = &self.preview {
                    return self.activate(client, theme.manifest.id.clone());
                }
            }
            Message::Reset if !self.busy => return self.activate(client, DEFAULT_ID.into()),
            Message::RequestRemove => self.removing = true,
            Message::CancelRemove => self.removing = false,
            Message::Remove if !self.busy && self.removing => {
                let (Some(client), Some(theme)) = (client, self.preview.as_ref()) else {
                    return Task::none();
                };
                let path = format!("{PATH}/{}", path_segment(&theme.manifest.id));
                self.busy = true;
                return Task::perform(
                    async move {
                        client
                            .delete_json::<DeleteTheme>(&path)
                            .await
                            .map(|result| result.active_id)
                    },
                    Message::Changed,
                );
            }
            Message::Changed(result) => {
                self.busy = false;
                self.removing = false;
                if let Err(error) = result {
                    self.problem = Some(error.to_string());
                } else {
                    return self.refresh(client);
                }
            }
            _ => {}
        }
        Task::none()
    }

    fn activate(&mut self, client: Option<ApiClient>, theme_id: String) -> Task<Message> {
        let Some(client) = client else {
            return Task::none();
        };
        self.busy = true;
        self.problem = None;
        Task::perform(
            async move {
                client
                    .put_json::<_, ActiveTheme>("/api/themes/active", &ActivateTheme { theme_id })
                    .await
                    .map(|response| response.active_id)
            },
            Message::Changed,
        )
    }

    fn open_directory(&mut self, path: String) -> Task<Message> {
        let Some(browser) = &mut self.browser else {
            return Task::none();
        };
        self.problem = None;
        self.browser_revision += 1;
        let revision = self.browser_revision;
        browser.loading = true;
        Task::perform(super::panel::list_directory(path), move |result| {
            Message::Directory(revision, result)
        })
    }
}

async fn detail(client: &ApiClient, id: &str) -> Result<ThemeView, NetError> {
    client
        .get_json::<ThemeResponse>(&format!("{PATH}/{}", path_segment(id)))
        .await
        .map(|response| response.theme)
}

fn home() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into())
}
