//! Native settings controls and a bounded local JSON file chooser.

use std::path::{Path, PathBuf};

use iced::{
    Element, Length,
    widget::{button, column, container, pick_list, row, scrollable},
};
use mc_shared::themes::MAX_MANIFEST_BYTES;
use tokio::io::AsyncReadExt;

use super::{
    render::{Resolved, text, text_input},
    session::{Message, Session},
};
use crate::theme;

const LIST_LIMIT: usize = 256;

#[derive(Debug, Default)]
pub struct Browser {
    pub path: String,
    pub listing: Option<Listing>,
    pub loading: bool,
}

#[derive(Clone, Debug)]
pub struct Listing {
    pub path: String,
    pub parent: Option<String>,
    entries: Vec<Entry>,
    truncated: bool,
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    path: String,
    directory: bool,
}

fn path_string(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "此目录名称无法显示".into())
}

pub(super) async fn list_directory(path: String) -> Result<Listing, String> {
    let root = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| "无法打开所选目录")?;
    let mut reader = tokio::fs::read_dir(&root)
        .await
        .map_err(|_| "无法浏览所选目录")?;
    let mut entries = Vec::new();
    let mut scanned = 0;
    while scanned < 4096
        && entries.len() < LIST_LIMIT
        && let Some(entry) = reader.next_entry().await.map_err(|_| "无法读取目录项目")?
    {
        scanned += 1;
        let kind = entry
            .file_type()
            .await
            .map_err(|_| "无法读取目录项目类型")?;
        let path = entry.path();
        if !kind.is_dir() && !(kind.is_file() && json_file(&path)) {
            continue;
        }
        if let (Some(name), Some(path)) = (entry.file_name().to_str(), path.to_str()) {
            entries.push(Entry {
                name: name.to_owned(),
                path: path.to_owned(),
                directory: kind.is_dir(),
            });
        }
    }
    entries.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(Listing {
        path: path_string(&root)?,
        parent: root.parent().map(path_string).transpose()?,
        truncated: scanned == 4096 || entries.len() == LIST_LIMIT,
        entries,
    })
}

fn json_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

pub(super) async fn read_manifest(path: String) -> Result<Vec<u8>, String> {
    let path = PathBuf::from(path);
    if !json_file(&path) {
        return Err("请选择 .json 主题文件".into());
    }
    let metadata = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|_| "无法读取所选主题文件")?;
    if !metadata.is_file() || metadata.len() > MAX_MANIFEST_BYTES as u64 {
        return Err("主题必须为不超过 32 KiB 的普通文件".into());
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "无法打开所选主题文件")?;
    let mut bytes = Vec::new();
    file.take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "无法读取主题文件内容")?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err("主题清单超过 32 KiB".into());
    }
    Ok(bytes)
}

fn control<'a>(label: &'static str, message: Option<Message>) -> iced::widget::Button<'a, Message> {
    button(text(label))
        .style(theme::ghost_button)
        .on_press_maybe(message)
}

impl Session {
    pub fn view(&self, available: bool) -> Element<'_, Message> {
        let mut content = column![text("界面主题").size(theme::text_size(14.0))].spacing(8);
        if let Some(error) = &self.problem {
            content = content.push(text(error).color(theme::tokens().danger));
        }
        if !available {
            return content.push(text("连接本地服务后可管理主题")).into();
        }

        if let Some(index) = &self.catalog {
            let selected = self
                .preview
                .as_ref()
                .and_then(|view| index.items.iter().find(|item| item.id == view.manifest.id))
                .or_else(|| index.items.iter().find(|item| item.id == index.active_id));
            let active = index.items.iter().find(|item| item.id == index.active_id);
            content = content.push(text(format!(
                "当前主题 · {}",
                active.map_or("内建默认", |item| &item.name)
            )));
            content = content.push(
                row![
                    pick_list(index.items.as_slice(), selected.cloned(), Message::Preview)
                        .width(Length::Fill),
                    control("导入主题文件", (!self.busy).then_some(Message::Browse)),
                    control("恢复默认主题", (!self.busy).then_some(Message::Reset)),
                ]
                .spacing(8),
            );
        } else {
            content = content.push(control("重新读取主题", Some(Message::Refresh)));
        }
        if let Some(view) = &self.preview {
            let resolved = Resolved::new(&view.manifest);
            let sample = column![
                text(format!("预览 · {}", view.manifest.name))
                    .font(resolved.ui)
                    .size(resolved.size_for(16.0))
                    .color(resolved.tokens.text),
                text("收件箱 · 这是一封示例邮件")
                    .font(resolved.ui)
                    .size(f32::from(resolved.size))
                    .color(resolved.tokens.text_muted),
                text(&view.manifest.id)
                    .font(resolved.mono)
                    .size(resolved.size_for(12.0))
                    .color(resolved.tokens.accent),
            ]
            .spacing(4);
            content = content.push(container(sample).padding(12).width(Length::Fill).style(
                move |_| container::Style {
                    background: Some(resolved.tokens.surface.into()),
                    border: iced::Border {
                        color: resolved.tokens.accent_line,
                        width: 1.0,
                        radius: resolved.tokens.radii.card.into(),
                    },
                    ..container::Style::default()
                },
            ));
            content = content.push(
                row![
                    button(text("应用此主题"))
                        .style(theme::primary_button)
                        .on_press_maybe((!self.busy).then_some(Message::Apply)),
                    if self.removing {
                        control("确认删除主题", (!self.busy).then_some(Message::Remove))
                    } else {
                        control(
                            "删除此主题",
                            (!view.built_in && !self.busy).then_some(Message::RequestRemove),
                        )
                    },
                ]
                .spacing(8),
            );
            if self.removing {
                content = content.push(control("取消删除", Some(Message::CancelRemove)));
            }
        }
        if let Some(browser) = &self.browser {
            content = content.push(browser.view(self.busy));
        }
        content.into()
    }
}

impl Browser {
    fn view(&self, busy: bool) -> Element<'_, Message> {
        let mut picker = column![
            text("选择主题 JSON 文件"),
            row![
                text_input("目录或文件路径", &self.path).on_input(Message::BrowsePath),
                control(
                    "打开目录",
                    (!self.loading && !busy).then(|| Message::OpenDirectory(self.path.clone()))
                ),
                control(
                    "导入所选文件",
                    (!busy).then(|| Message::Import(self.path.clone()))
                ),
                control("取消", (!busy).then_some(Message::CancelBrowse)),
            ]
            .spacing(8),
        ]
        .spacing(8);
        if let Some(listing) = &self.listing {
            let mut entries = column![control(
                "上一级目录",
                listing.parent.clone().map(Message::OpenDirectory)
            )]
            .spacing(4);
            for entry in &listing.entries {
                let action = if entry.directory {
                    Message::OpenDirectory(entry.path.clone())
                } else {
                    Message::BrowsePath(entry.path.clone())
                };
                let label = if entry.directory {
                    format!("{} /", entry.name)
                } else {
                    entry.name.clone()
                };
                entries = entries.push(
                    button(text(label))
                        .style(theme::ghost_button)
                        .width(Length::Fill)
                        .on_press_maybe((!busy).then_some(action)),
                );
            }
            if listing.truncated {
                entries = entries.push(text("此处只显示部分项目，可直接填写文件路径。"));
            }
            picker = picker.push(scrollable(entries).height(152));
        }
        container(picker)
            .padding(12)
            .style(theme::sunken_style)
            .into()
    }
}
