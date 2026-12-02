use std::{
    fmt,
    path::{Path, PathBuf},
};

use iced::{
    Element, Length, Task,
    widget::{button, checkbox, column, pick_list, row, text, text_input},
};
use mc_shared::api::{AccountView, MessageListResponse};
use reqwest::multipart::{Form, Part};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::{net::ApiClient, theme};

const MAX_FILE: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Format {
    #[default]
    Profile,
    Calendar,
    Contacts,
    Mail,
}

impl Format {
    const ALL: [Self; 4] = [Self::Profile, Self::Calendar, Self::Contacts, Self::Mail];
    const fn url(self) -> &'static str {
        match self {
            Self::Profile => "/api/io/profile",
            Self::Calendar => "/api/io/ics",
            Self::Contacts => "/api/io/vcard",
            Self::Mail => "/api/io/mbox",
        }
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Profile => "个人档案 ZIP",
            Self::Calendar => "日历 ICS",
            Self::Contacts => "联系人 vCard",
            Self::Mail => "收件箱 mbox",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Account {
    id: String,
    label: String,
}
impl fmt::Display for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Finished {
    Exported,
    Imported { imported: u64, duplicates: u64 },
    Restored,
}

#[derive(Clone, Debug)]
pub(crate) enum Action {
    Format(Format),
    LoadPath(String),
    SavePath(String),
    Account(Account),
    Confirm(bool),
    Import,
    Export,
    Finished(Result<Finished, String>),
}

#[derive(Default)]
pub(super) struct Archive {
    format: Format,
    upload: String,
    download: String,
    account: Option<Account>,
    confirmed: bool,
    running: bool,
    notice: Option<(bool, String)>,
}

impl Archive {
    pub fn update(&mut self, action: Action, client: Option<ApiClient>) -> Task<Action> {
        match action {
            Action::Finished(result) => {
                self.running = false;
                self.confirmed = false;
                self.notice = Some(match result {
                    Ok(Finished::Restored) => (true, "档案恢复完成".into()),
                    Ok(Finished::Exported) => (true, "导出完成".into()),
                    Ok(Finished::Imported {
                        imported,
                        duplicates,
                    }) => (
                        true,
                        format!("已导入 {imported} 条，跳过 {duplicates} 条重复记录"),
                    ),
                    Err(message) => (false, message),
                });
            }
            _ if self.running => return Task::none(),
            Action::Format(value) => {
                self.format = value;
                self.notice = None;
                self.confirmed = false;
            }
            Action::LoadPath(value) => {
                self.upload = value;
                self.confirmed = false;
            }
            Action::SavePath(value) => self.download = value,
            Action::Account(value) => self.account = Some(value),
            Action::Confirm(value) => self.confirmed = value,
            Action::Import | Action::Export => {
                let Some(client) = client else {
                    return Task::none();
                };
                let importing = matches!(action, Action::Import);
                if importing && !self.allowed() {
                    return Task::none();
                }
                if self.format == Format::Mail && self.account.is_none() {
                    return Task::none();
                }
                let format = self.format;
                let account = self.account.as_ref().map(|item| item.id.clone());
                let path = PathBuf::from(if importing {
                    self.upload.trim()
                } else {
                    self.download.trim()
                });
                if !path.is_absolute() {
                    self.notice = Some((false, "请输入包含文件名的绝对路径".into()));
                    return Task::none();
                }
                self.running = true;
                self.notice = None;
                return Task::perform(
                    async move {
                        if importing {
                            upload(&client, format, &path, account).await
                        } else {
                            download(&client, format, &path, account).await
                        }
                    },
                    Action::Finished,
                );
            }
        }
        Task::none()
    }

    fn allowed(&self) -> bool {
        self.format != Format::Profile || self.confirmed
    }

    pub fn view(&self, accounts: &[AccountView], online: bool) -> Element<'_, Action> {
        let options = accounts
            .iter()
            .map(|row| Account {
                id: row.id.clone(),
                label: row.label.clone(),
            })
            .collect::<Vec<_>>();
        let enabled =
            online && !self.running && (self.format != Format::Mail || self.account.is_some());
        let mut fields =
            column![pick_list(Format::ALL, Some(self.format), Action::Format).width(Length::Fill)]
                .spacing(10);
        match self.format {
            Format::Mail => {
                fields = fields.push(
                    pick_list(options, self.account.as_ref(), Action::Account)
                        .placeholder("选择邮箱账号")
                        .width(Length::Fill),
                );
                fields = fields
                    .push(text("导入到所选账号的收件箱，导出最多 10,000 封收件箱邮件。").size(12));
            }
            Format::Profile => {
                fields = fields
                    .push(text("备份个人档案、公开偏好、联系人、日历、规则和主题。").size(13));
            }
            Format::Contacts | Format::Calendar => {}
        }
        fields = fields.push(
            row![
                text_input("导出文件的完整路径", &self.download)
                    .on_input(Action::SavePath)
                    .padding(10)
                    .width(Length::Fill),
                button(text("导出"))
                    .style(theme::ghost_button)
                    .on_press_maybe(
                        (enabled && !self.download.trim().is_empty()).then_some(Action::Export)
                    ),
            ]
            .spacing(8)
            .align_y(iced::Center),
        );
        fields = fields.push(
            row![
                text_input("要导入的文件的完整路径", &self.upload)
                    .on_input(Action::LoadPath)
                    .padding(10)
                    .width(Length::Fill),
                button(text(if self.format == Format::Profile {
                    "恢复档案"
                } else {
                    "导入"
                }))
                .style(theme::primary_button)
                .on_press_maybe(
                    (enabled && self.allowed() && !self.upload.trim().is_empty())
                        .then_some(Action::Import)
                ),
            ]
            .spacing(8)
            .align_y(iced::Center),
        );
        if self.format == Format::Profile {
            fields = fields.push(
                checkbox(self.confirmed)
                    .label("确认合并备份并替换个人档案与已指定偏好")
                    .on_toggle(Action::Confirm),
            );
        }
        if self.running {
            fields = fields.push(text("正在处理归档文件…").size(13));
        }
        if let Some((ok, message)) = &self.notice {
            fields = fields.push(text(message).color(if *ok {
                theme::TOKENS.success
            } else {
                theme::TOKENS.danger
            }));
        }
        fields.into()
    }
}

async fn upload(
    client: &ApiClient,
    format: Format,
    path: &Path,
    account: Option<String>,
) -> Result<Finished, String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "无法打开导入文件".to_owned())?;
    let meta = file
        .metadata()
        .await
        .map_err(|_| "无法读取导入文件信息".to_owned())?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err("文件不合法或超过 2 GiB".into());
    }
    let part = Part::stream_with_length(
        reqwest::Body::wrap_stream(ReaderStream::new(file)),
        meta.len(),
    )
    .file_name("archive");
    let mut form = Form::new().part("file", part);
    if format == Format::Profile {
        form = form.text("confirm", "true");
    }
    if let Some(id) = account.filter(|_| format == Format::Mail) {
        form = form.text("accountId", id);
    }
    let reply: serde_json::Value = client
        .archive_upload(format.url(), form)
        .await
        .map_err(|error| error.to_string())?;
    if format == Format::Profile {
        return if reply["ok"] == true {
            Ok(Finished::Restored)
        } else {
            Err("服务未确认恢复".into())
        };
    }
    match (reply["imported"].as_u64(), reply["duplicates"].as_u64()) {
        (Some(imported), Some(duplicates)) => Ok(Finished::Imported {
            imported,
            duplicates,
        }),
        _ => Err("服务未返回导入结果".into()),
    }
}

async fn inbox(client: &ApiClient, account: &str) -> Result<serde_json::Value, String> {
    let mut cursor = None::<String>;
    let mut ids = Vec::new();
    loop {
        let path = format!(
            "/api/messages?accountId={}&limit=200{}",
            crate::net::path_segment(account),
            cursor.as_deref().map_or_else(String::new, |s| format!(
                "&cursor={}",
                crate::net::path_segment(s)
            ))
        );
        let page: MessageListResponse = client
            .get_json(&path)
            .await
            .map_err(|error| error.to_string())?;
        ids.extend(page.items.into_iter().map(|item| item.id));
        if ids.len() > 10_000 {
            return Err("收件箱超过 10,000 封，无法一次导出".into());
        }
        if page.next_cursor.is_none() {
            break;
        }
        if page.next_cursor == cursor {
            return Err("服务返回了重复游标".into());
        }
        cursor = page.next_cursor;
    }
    if ids.is_empty() {
        return Err("收件箱没有邮件可导出".into());
    }
    Ok(serde_json::json!({"messageIds":ids}))
}

async fn download(
    client: &ApiClient,
    format: Format,
    path: &Path,
    account: Option<String>,
) -> Result<Finished, String> {
    let body = match account.as_deref().filter(|_| format == Format::Mail) {
        Some(id) => Some(inbox(client, id).await?),
        None => None,
    };
    let route = if format == Format::Mail {
        "/api/io/mbox/export"
    } else {
        format.url()
    };
    let mut response = client
        .archive_response(route, body.as_ref())
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("导出失败（HTTP {}）", response.status().as_u16()));
    }
    let parent = path.parent().ok_or_else(|| "请选择有效的目录".to_owned())?;
    let temp =
        tempfile::NamedTempFile::new_in(parent).map_err(|_| "无法在目标目录保存文件".to_owned())?;
    let mut file =
        tokio::fs::File::from_std(temp.reopen().map_err(|_| "无法写入目标文件".to_owned())?);
    let mut written = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "下载未完成".to_owned())?
    {
        written += chunk.len() as u64;
        if written > MAX_FILE {
            return Err("导出文件超过 2 GiB".into());
        }
        file.write_all(&chunk)
            .await
            .map_err(|_| "保存导出文件失败".to_owned())?;
    }
    file.sync_data()
        .await
        .map_err(|_| "保存导出文件失败".to_owned())?;
    drop(file);
    temp.persist_noclobber(path)
        .map_err(|_| "无法保存，目标文件可能已存在".to_owned())?;
    Ok(Finished::Exported)
}
