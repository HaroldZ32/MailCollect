//! Offline EML import and export entry in the live mailbox.
use std::path::PathBuf;

use iced::{
    Element, Length, Task,
    widget::{button, column, row, text, text_input},
};
use mc_shared::api::{EmlExportInput, EmlImportResponse};
use tokio::io::AsyncReadExt;

use crate::pages::reader::save_bytes;
use crate::{
    net::{ApiClient, path_segment},
    theme,
};

const MAX_FILES: usize = 32;
const MAX_FILE: u64 = 25 * 1024 * 1024;
const MAX_TOTAL: usize = 39 * 1024 * 1024;

#[derive(Debug, Clone)]
pub enum Message {
    Toggle,
    Path(String),
    Add,
    Remove(usize),
    Select(String, bool),
    ExportPath(String),
    Import,
    Export,
    Imported(Result<EmlImportResponse, String>),
    Exported(Result<(), String>),
}

#[derive(Default)]
pub(super) struct Eml {
    pub(super) open: bool,
    path: String,
    files: Vec<PathBuf>,
    selected: Vec<String>,
    export_path: String,
    pending: bool,
    status: Option<String>,
}

impl Eml {
    pub(super) fn selected(&self, id: &str) -> bool {
        self.selected.iter().any(|value| value == id)
    }

    pub(super) fn clear_selection(&mut self) {
        self.selected.clear();
    }

    pub(super) fn update(
        &mut self,
        message: Message,
        client: Option<ApiClient>,
        account: Option<&str>,
    ) -> Task<Message> {
        match message {
            Message::Toggle => self.open = !self.open,
            Message::Path(value) => self.path = value,
            Message::Add => match file_path(&self.path) {
                Ok(path) if self.files.len() < MAX_FILES && !self.files.contains(&path) => {
                    self.files.push(path);
                    self.path.clear();
                    self.status = None;
                }
                Ok(_) => self.status = Some("文件已选，或超出一批 32 个文件的上限。".into()),
                Err(error) => self.status = Some(error),
            },
            Message::Remove(index) if index < self.files.len() => {
                self.files.remove(index);
            }
            Message::Remove(_) => {}
            Message::Select(id, true) if !self.selected(&id) => self.selected.push(id),
            Message::Select(id, false) => self.selected.retain(|value| value != &id),
            Message::Select(_, true) => {}
            Message::ExportPath(path) => self.export_path = path,
            Message::Import => {
                if let (Some(client), Some(account)) = (client, account)
                    && !self.pending
                    && !self.files.is_empty()
                {
                    self.pending = true;
                    let files = self.files.clone();
                    let id = account.to_owned();
                    return Task::perform(import(client, id, files), Message::Imported);
                }
            }
            Message::Export => {
                if let Some(client) = client
                    && !self.pending
                    && !self.selected.is_empty()
                {
                    match file_path(&self.export_path) {
                        Ok(path) => {
                            self.pending = true;
                            return Task::perform(
                                export(client, self.selected.clone(), path),
                                Message::Exported,
                            );
                        }
                        Err(error) => self.status = Some(error),
                    }
                }
            }
            Message::Imported(result) => {
                self.pending = false;
                self.status = Some(match result {
                    Ok(response) => {
                        self.files.clear();
                        let duplicates =
                            response.items.iter().filter(|item| item.duplicate).count();
                        format!(
                            "新增 {} 封，重复 {} 封",
                            response.items.len() - duplicates,
                            duplicates
                        )
                    }
                    Err(error) => error,
                });
            }
            Message::Exported(result) => {
                self.pending = false;
                self.status = Some(result.map_or_else(|error| error, |()| "原件导出完成。".into()));
            }
        }
        Task::none()
    }

    pub(super) fn view(&self, account_selected: bool, online: bool) -> Element<'_, Message> {
        if !self.open {
            return button("EML 导入与导出")
                .style(theme::ghost_button)
                .on_press(Message::Toggle)
                .into();
        }
        let mut panel = column![
            button("收起 EML 操作")
                .style(theme::ghost_button)
                .on_press(Message::Toggle)
        ];
        if account_selected {
            panel = panel.push(
                row![
                    text_input("输入 .eml 文件绝对路径", &self.path)
                        .on_input(Message::Path)
                        .on_submit(Message::Add),
                    button("添加文件").on_press_maybe((!self.pending).then_some(Message::Add)),
                    button("导入到收件箱").on_press_maybe(
                        (online && !self.pending && !self.files.is_empty())
                            .then_some(Message::Import)
                    ),
                ]
                .spacing(6),
            );
        } else {
            panel = panel.push(text("导入前请选择一个账号。"));
        }
        for (index, file) in self.files.iter().enumerate() {
            panel = panel.push(
                row![
                    text(file.display().to_string()).size(11),
                    button("移除")
                        .on_press_maybe((!self.pending).then_some(Message::Remove(index)))
                ]
                .spacing(6),
            );
        }
        panel = panel.push(
            row![
                text_input(
                    "输入导出文件绝对路径（单封 .eml，多封 .mime）",
                    &self.export_path
                )
                .on_input(Message::ExportPath)
                .on_submit(Message::Export),
                button(text(format!("导出所选 {} 封", self.selected.len()))).on_press_maybe(
                    (online && !self.pending && !self.selected.is_empty())
                        .then_some(Message::Export)
                ),
            ]
            .spacing(6),
        );
        if let Some(status) = &self.status {
            panel = panel.push(text(status).size(12));
        }
        panel.width(Length::Fill).spacing(4).into()
    }
}

fn file_path(input: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(input.trim());
    if !path.is_absolute() || path.file_name().is_none() {
        return Err("请输入包含文件名的绝对路径。".into());
    }
    Ok(path)
}

async fn import(
    client: ApiClient,
    account: String,
    files: Vec<PathBuf>,
) -> Result<EmlImportResponse, String> {
    let mut form = reqwest::multipart::Form::new().text("accountId", account);
    let mut total = 0;
    for path in files {
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or("缺少文件名")?;
        let file = tokio::fs::File::open(&path)
            .await
            .map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| error.to_string())?;
        total += bytes.len();
        if bytes.len() as u64 > MAX_FILE || total > MAX_TOTAL {
            return Err("EML 文件超出导入限制。".into());
        }
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename)
            .mime_str("message/rfc822")
            .map_err(|error| error.to_string())?;
        form = form.part("files", part);
    }
    client
        .post_multipart("/api/io/eml", form)
        .await
        .map_err(|error| error.to_string())
}

async fn export(client: ApiClient, ids: Vec<String>, path: PathBuf) -> Result<(), String> {
    let bytes = match ids.as_slice() {
        [id] => {
            client
                .get_bytes(&format!("/api/messages/{}/eml", path_segment(id)))
                .await
        }
        _ => {
            client
                .post_json_bytes("/api/io/eml/export", &EmlExportInput { ids })
                .await
        }
    }
    .map_err(|error| error.to_string())?;
    save_bytes(&path, &bytes)
        .await
        .map_err(|error| error.to_string())
}
