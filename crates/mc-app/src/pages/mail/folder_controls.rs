mod view;

use iced::Task;
use mc_shared::api::m2_folders::{ChangeFolder, CreateFolder, FolderPreferences, FolderResult};

use super::{FolderView, Mailbox, Message};
use crate::net::{ApiClient, NetError, path_segment};

#[derive(Debug, Clone, Default)]
enum Form {
    #[default]
    Closed,
    Create,
    Edit(String),
}

#[derive(Debug, Clone)]
pub enum Action {
    Create,
    Edit(String),
    Input(String),
    Cancel,
    SavePath,
    SetParent(Option<String>),
    Preferences(FolderPreferences),
    ConfirmDelete,
    Delete,
    Drag(String),
    Drop(Option<String>),
    CancelDrag,
    Saved(u64, Option<String>, Result<Option<FolderView>, NetError>),
}

#[derive(Default)]
pub(super) struct Controls {
    form: Form,
    path: String,
    pending: bool,
    deleting: bool,
    dragging: Option<String>,
    error: Option<String>,
}

enum Write {
    Create(CreateFolder),
    Change(String, ChangeFolder),
    Preferences(String, FolderPreferences),
    Delete(String),
}

impl Write {
    fn id(&self) -> Option<String> {
        match self {
            Self::Create(_) => None,
            Self::Change(id, _) | Self::Preferences(id, _) | Self::Delete(id) => Some(id.clone()),
        }
    }

    async fn request(self, client: ApiClient) -> Result<Option<FolderView>, NetError> {
        let result: FolderResult = match self {
            Self::Create(input) => client.post_json("/api/folders", &input).await?,
            Self::Change(id, input) => {
                client
                    .patch_json(&format!("/api/folders/{}", path_segment(&id)), &input)
                    .await?
            }
            Self::Preferences(id, input) => {
                client
                    .patch_json(
                        &format!("/api/folders/{}/preferences", path_segment(&id)),
                        &input,
                    )
                    .await?
            }
            Self::Delete(id) => {
                client
                    .delete_json::<serde_json::Value>(&format!(
                        "/api/folders/{}",
                        path_segment(&id)
                    ))
                    .await?;
                return Ok(None);
            }
        };
        Ok(Some(result.folder))
    }
}

impl Mailbox {
    pub(super) fn reset_folder_controls(&mut self) {
        self.folder_session = self.folder_session.wrapping_add(1);
        self.folder_controls = Controls::default();
    }

    pub(super) fn finish_folder_list(&mut self, rows: Vec<FolderView>) -> Task<Message> {
        let selected = self
            .folders
            .iter()
            .find(|row| Some(&row.path) == self.filters.folder.as_ref());
        let replacement = selected.map(|selected| {
            rows.iter()
                .find(|row| row.id == selected.id)
                .map(|row| row.path.clone())
        });
        self.folders = rows;
        if let Some(next) = replacement
            && self.filters.folder != next
        {
            self.filters.folder = next;
            return Task::batch([self.load_views(), self.reload_page()]);
        }
        self.load_views()
    }

    pub(super) fn update_folder_controls(&mut self, action: Action) -> Task<Message> {
        let Some(account) = self.filters.account_id.clone() else {
            return Task::none();
        };
        if let Action::Saved(session, id, result) = action {
            if session != self.folder_session {
                return Task::none();
            }
            self.folder_controls.pending = false;
            return self.finish_folder_write(id, result);
        }
        if self.folder_controls.pending {
            return Task::none();
        }
        let current = match &self.folder_controls.form {
            Form::Edit(id) => Some(id.clone()),
            _ => None,
        };
        let controls = &mut self.folder_controls;
        let write = match action {
            Action::Create => {
                *controls = Controls {
                    form: Form::Create,
                    ..Controls::default()
                };
                None
            }
            Action::Edit(id) => {
                if let Some(folder) = self.folders.iter().find(|folder| folder.id == id) {
                    *controls = Controls {
                        form: Form::Edit(id),
                        path: folder.path.clone(),
                        ..Controls::default()
                    };
                }
                None
            }
            Action::Input(path) => {
                controls.path = path;
                None
            }
            Action::Cancel => {
                *controls = Controls::default();
                None
            }
            Action::SavePath => match &controls.form {
                Form::Closed => None,
                Form::Create => Some(Write::Create(CreateFolder {
                    account_id: account.clone(),
                    path: controls.path.clone(),
                })),
                Form::Edit(id) => Some(Write::Change(
                    id.clone(),
                    ChangeFolder {
                        path: Some(controls.path.clone()),
                        parent_id: None,
                    },
                )),
            },
            Action::SetParent(parent) => current.map(|id| {
                Write::Change(
                    id,
                    ChangeFolder {
                        path: None,
                        parent_id: Some(parent),
                    },
                )
            }),
            Action::Preferences(patch) => current.map(|id| Write::Preferences(id, patch)),
            Action::ConfirmDelete => {
                controls.deleting = true;
                None
            }
            Action::Delete => current.filter(|_| controls.deleting).map(Write::Delete),
            Action::Drag(id) => {
                controls.dragging = Some(id);
                None
            }
            Action::Drop(parent) => controls
                .dragging
                .take()
                .filter(|id| parent.as_ref() != Some(id))
                .map(|id| {
                    Write::Change(
                        id,
                        ChangeFolder {
                            path: None,
                            parent_id: Some(parent),
                        },
                    )
                }),
            Action::CancelDrag => {
                controls.dragging = None;
                None
            }
            Action::Saved(..) => None,
        };
        let (Some(write), Some(client)) = (write, self.client.clone().filter(|_| self.online))
        else {
            return Task::none();
        };
        let id = write.id();
        controls.pending = true;
        controls.error = None;
        let session = self.folder_session;
        Task::perform(write.request(client), move |result| {
            Message::FolderControl(Action::Saved(session, id.clone(), result))
        })
    }

    fn finish_folder_write(
        &mut self,
        id: Option<String>,
        result: Result<Option<FolderView>, NetError>,
    ) -> Task<Message> {
        match result {
            Ok(folder) => {
                let deleted_selected = folder.is_none()
                    && self
                        .m2
                        .active
                        .as_ref()
                        .is_some_and(|active| Some(active.id.as_str()) == id.as_deref());
                if deleted_selected {
                    self.reset_views(true);
                }
                let original = self
                    .folders
                    .iter()
                    .find(|row| Some(row.id.as_str()) == id.as_deref());
                if original.is_some_and(|row| Some(&row.path) == self.filters.folder.as_ref()) {
                    self.filters.folder = folder.as_ref().map(|row| row.path.clone());
                }
                self.folder_controls = match folder {
                    Some(row) => Controls {
                        form: Form::Edit(row.id),
                        path: row.path,
                        ..Controls::default()
                    },
                    None => Controls::default(),
                };
                Task::batch([self.load_folders(), self.load_views(), self.reload_page()])
            }
            Err(error) => {
                self.folder_controls.error = Some(error.to_string());
                Task::none()
            }
        }
    }
}
