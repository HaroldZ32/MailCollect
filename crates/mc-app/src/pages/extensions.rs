//! Local extension manager using only the authenticated API.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use iced::{
    Element, Length, Task,
    widget::{button, checkbox, column, container, row, scrollable, space, text, text_input},
};
use mc_shared::extensions::{
    Capability, ExtensionBody, ExtensionList, ExtensionView, Hooks, MAX_MANIFEST, MAX_MODULE, Patch,
};
use serde::Deserialize;
use tokio::io::AsyncReadExt as _;

use crate::{
    net::{ApiClient, path_segment},
    theme,
};

mod hooks;
pub(super) use hooks::{render_column, run_command, run_transform};

pub(super) async fn fetch_hooks(client: ApiClient) -> Result<Hooks, String> {
    client
        .get_json("/api/extensions/hooks")
        .await
        .map_err(|error| error.to_string())
}

#[derive(Debug, Clone)]
pub enum Message {
    Refresh,
    ManifestPath(String),
    ModulePath(String),
    Install,
    Loaded(u64, Result<ExtensionList, String>),
    Grant(String, Capability, bool),
    ApplyGrants(String),
    Enabled(String, bool),
    AskDelete(String),
    CancelDelete,
    Delete(String),
    Changed(Result<(), String>),
}

pub struct ExtensionsPage {
    client: Option<ApiClient>,
    items: Vec<ExtensionView>,
    manifest: String,
    module: String,
    selections: std::collections::BTreeMap<String, BTreeSet<Capability>>,
    remove: Option<String>,
    loading: bool,
    writing: bool,
    read: u64,
    error: Option<String>,
}

impl ExtensionsPage {
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            items: Vec::new(),
            manifest: String::new(),
            module: String::new(),
            selections: Default::default(),
            remove: None,
            loading: false,
            writing: false,
            read: 0,
            error: None,
        }
    }

    pub fn load(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.read = self.read.wrapping_add(1);
        let revision = self.read;
        self.loading = true;
        Task::perform(
            async move {
                client
                    .get_json("/api/extensions")
                    .await
                    .map_err(|error| error.to_string())
            },
            move |result| Message::Loaded(revision, result),
        )
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Refresh => return self.load(),
            Message::ManifestPath(value) => self.manifest = value,
            Message::ModulePath(value) => self.module = value,
            Message::Loaded(revision, result) if revision == self.read => {
                self.loading = false;
                match result {
                    Ok(list) => {
                        self.selections
                            .retain(|id, _| list.items.iter().any(|item| &item.manifest.id == id));
                        self.items = list.items;
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            Message::Loaded(..) => {}
            Message::Install if !self.writing => {
                let Some(client) = self.client.clone() else {
                    return Task::none();
                };
                match (file_path(&self.manifest), file_path(&self.module)) {
                    (Some(manifest), Some(module)) => {
                        self.writing = true;
                        self.error = None;
                        return Task::perform(install(client, manifest, module), Message::Changed);
                    }
                    _ => self.error = Some("请选择清单与 Wasm 文件的绝对路径。".into()),
                }
            }
            Message::Grant(id, capability, allow) => {
                let Some(item) = self.items.iter().find(|item| item.manifest.id == id) else {
                    return Task::none();
                };
                let grants = self
                    .selections
                    .entry(id)
                    .or_insert_with(|| item.grants.iter().copied().collect());
                if allow {
                    grants.insert(capability);
                } else {
                    grants.remove(&capability);
                }
            }
            Message::ApplyGrants(id) => {
                let Some(selection) = self.selections.remove(&id) else {
                    return Task::none();
                };
                return self.patch(
                    id,
                    Patch {
                        grants: Some(selection.into_iter().collect()),
                        enabled: None,
                    },
                );
            }
            Message::Enabled(id, enabled) => {
                return self.patch(
                    id,
                    Patch {
                        enabled: Some(enabled),
                        grants: None,
                    },
                );
            }
            Message::AskDelete(id) => self.remove = Some(id),
            Message::CancelDelete => self.remove = None,
            Message::Delete(id) if !self.writing && self.remove.as_deref() == Some(&id) => {
                let Some(client) = self.client.clone() else {
                    return Task::none();
                };
                self.remove = None;
                self.writing = true;
                self.error = None;
                return Task::perform(
                    async move {
                        #[derive(Deserialize)]
                        struct Deleted {
                            ok: bool,
                        }
                        let result: Deleted = client
                            .delete_json(&extension_path(&id))
                            .await
                            .map_err(|error| error.to_string())?;
                        result
                            .ok
                            .then_some(())
                            .ok_or_else(|| "服务未确认卸载。".into())
                    },
                    Message::Changed,
                );
            }
            Message::Changed(result) => {
                self.writing = false;
                self.error = result.err();
                return self.load();
            }
            Message::Install | Message::Delete(_) => {}
        }
        Task::none()
    }

    fn patch(&mut self, id: String, patch: Patch) -> Task<Message> {
        let Some(client) = self.client.clone().filter(|_| !self.writing) else {
            return Task::none();
        };
        self.writing = true;
        self.error = None;
        Task::perform(
            async move {
                client
                    .patch_json::<_, ExtensionBody>(&extension_path(&id), &patch)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
            Message::Changed,
        )
    }

    pub fn view(&self) -> Element<'_, Message> {
        let available = self.client.is_some() && !self.writing;
        let import = column![
            text("安装本地扩展").size(17),
            text_input("清单 JSON 的绝对路径", &self.manifest)
                .on_input(Message::ManifestPath)
                .padding(9),
            text_input("Wasm 文件的绝对路径", &self.module)
                .on_input(Message::ModulePath)
                .padding(9),
            button("安装")
                .style(theme::primary_button)
                .on_press_maybe(available.then_some(Message::Install)),
        ]
        .spacing(8)
        .width(Length::Fill);
        let mut items = column![
            row![
                text("已安装的扩展").size(20),
                space::horizontal(),
                button("刷新")
                    .style(theme::ghost_button)
                    .on_press_maybe(available.then_some(Message::Refresh))
            ]
            .align_y(iced::Center)
        ]
        .spacing(12);
        if let Some(error) = &self.error {
            items = items.push(text(error).color(theme::TOKENS.danger).size(13));
        }
        if self.client.is_none() {
            items = items.push(text("本地服务未连接，扩展管理不可用。"));
        } else if self.loading {
            items = items.push(text("正在读取扩展…"));
        } else if self.items.is_empty() {
            items = items.push(text("还没有安装扩展。"));
        }
        for item in &self.items {
            items = items.push(self.card(item, available));
        }
        items = items.push(container(import).padding(16).style(theme::sunken_style));
        scrollable(container(items).padding(20))
            .height(Length::Fill)
            .into()
    }

    fn card<'a>(&'a self, item: &'a ExtensionView, available: bool) -> Element<'a, Message> {
        let id = &item.manifest.id;
        let status = if item.enabled {
            "已启用"
        } else {
            "已停用"
        };
        let mut content = column![
            row![
                text(&item.manifest.name).size(17),
                text(&item.manifest.version).size(12),
                space::horizontal(),
                text(status).size(12)
            ]
            .spacing(8),
            text(id).size(12).color(theme::TOKENS.text_muted)
        ]
        .spacing(8);
        for capability in &item.manifest.permissions {
            let selected = self.selections.get(id).map_or_else(
                || item.grants.contains(capability),
                |draft| draft.contains(capability),
            );
            let (id, capability) = (id.clone(), *capability);
            let checkbox = checkbox(selected).label(capability.label());
            content = content.push(if available {
                checkbox.on_toggle(move |on| Message::Grant(id.clone(), capability, on))
            } else {
                checkbox
            });
        }
        let enable = available && (item.enabled || item.can_enable());
        content = content.push(
            row![
                button("保存授权")
                    .style(theme::ghost_button)
                    .on_press_maybe(
                        (available && self.selections.contains_key(id))
                            .then_some(Message::ApplyGrants(id.clone()))
                    ),
                button(if item.enabled { "停用" } else { "启用" })
                    .style(theme::primary_button)
                    .on_press_maybe(enable.then_some(Message::Enabled(id.clone(), !item.enabled))),
                button("卸载")
                    .style(theme::ghost_button)
                    .on_press_maybe(available.then_some(Message::AskDelete(id.clone()))),
            ]
            .spacing(8),
        );
        if self.remove.as_ref() == Some(id) {
            content = content.push(
                row![
                    text("卸载会移除模块和授权。").size(13),
                    button("确认卸载")
                        .style(theme::ghost_button)
                        .on_press_maybe(available.then_some(Message::Delete(id.clone()))),
                    button("取消")
                        .style(theme::ghost_button)
                        .on_press(Message::CancelDelete)
                ]
                .spacing(8),
            );
        }
        container(content)
            .padding(16)
            .width(Length::Fill)
            .style(theme::card_style)
            .into()
    }
}

fn extension_path(id: &str) -> String {
    format!("/api/extensions/{}", path_segment(id))
}

fn file_path(text: &str) -> Option<PathBuf> {
    let value = PathBuf::from(text.trim());
    (value.is_absolute() && value.file_name().is_some()).then_some(value)
}

async fn read(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "无法打开本地扩展文件。")?;
    let metadata = file
        .metadata()
        .await
        .map_err(|_| "无法检查本地扩展文件。")?;
    let limit = u64::try_from(limit).map_err(|_| "文件大小无效。")?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err("扩展文件无效或超出大小限制。".into());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "无法读取本地扩展文件。")?;
    if bytes.is_empty() || u64::try_from(bytes.len()).map_or(true, |length| length > limit) {
        return Err("扩展文件无效或超出大小限制。".into());
    }
    Ok(bytes)
}

async fn install(client: ApiClient, manifest: PathBuf, module: PathBuf) -> Result<(), String> {
    let (manifest, module) =
        tokio::try_join!(read(&manifest, MAX_MANIFEST), read(&module, MAX_MODULE))?;
    let form = reqwest::multipart::Form::new()
        .part(
            "manifest",
            reqwest::multipart::Part::bytes(manifest).file_name("manifest.json"),
        )
        .part(
            "module",
            reqwest::multipart::Part::bytes(module).file_name("module.wasm"),
        );
    client
        .post_multipart::<ExtensionBody>("/api/extensions", form)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}
