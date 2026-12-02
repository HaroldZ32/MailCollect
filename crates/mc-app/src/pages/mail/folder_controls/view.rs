use iced::widget::{
    button, checkbox, column, container, mouse_area, pick_list, row, text, text_input,
};
use iced::{Element, Length, Padding};

use super::{Action, Controls, FolderPreferences, FolderView, Form, Mailbox, Message};
use crate::pages::mail::status;
use crate::theme::{self, Severity};
use mc_shared::domain::FolderRole;

impl Mailbox {
    pub(in crate::pages::mail) fn folder_row<'a>(
        &'a self,
        folder: &'a FolderView,
        navigation: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let controls = &self.folder_controls;
        let drag = self.online && !controls.pending && folder.role == FolderRole::Other;
        let grip = mouse_area(text("↕").size(13).color(theme::tokens().text_muted))
            .on_press(Message::FolderControl(Action::Drag(folder.id.clone())));
        let body = row![navigation].spacing(4).align_y(iced::Center);
        let body = if drag { body.push(grip) } else { body };
        let drop = if controls.dragging.is_some() {
            mouse_area(body).on_release(Message::FolderControl(Action::Drop(Some(
                folder.id.clone(),
            ))))
        } else {
            mouse_area(body)
        };
        let inset = u16::try_from(depth(&self.folders, folder).min(4)).unwrap_or_default() * 8;
        container(drop)
            .padding(Padding {
                left: f32::from(inset),
                ..Padding::ZERO
            })
            .into()
    }

    pub(in crate::pages::mail) fn folder_controls_view(&self) -> Element<'_, Message> {
        if self.filters.account_id.is_none() {
            return column![].into();
        }
        let controls = &self.folder_controls;
        let enabled = self.online && !controls.pending;
        let selected = self
            .folders
            .iter()
            .find(|row| match self.filters.folder.as_deref() {
                Some(path) => path == row.path,
                None => row.role == FolderRole::Inbox,
            });
        let mut panel = column![
            row![
                control("新建", enabled.then_some(Action::Create)),
                control(
                    "管理",
                    selected
                        .filter(|_| enabled)
                        .map(|row| Action::Edit(row.id.clone()))
                ),
            ]
            .spacing(4)
        ]
        .spacing(8);
        if controls.dragging.is_some() {
            panel = panel.push(
                mouse_area(text("拖到此处移至根目录").size(12))
                    .on_release(Message::FolderControl(Action::Drop(None))),
            );
            panel = panel.push(control("取消移动", Some(Action::CancelDrag)));
        }
        match &controls.form {
            Form::Closed => {}
            Form::Create => {
                panel = panel.push(path_editor(controls, enabled, "新文件夹路径"));
            }
            Form::Edit(id) => {
                if let Some(folder) = self.folders.iter().find(|row| row.id == *id) {
                    panel = panel.push(self.edit_folder(folder, enabled));
                }
            }
        }
        if controls.pending {
            panel = panel.push(text("正在保存…").size(12));
        }
        if let Some(error) = &controls.error {
            panel = panel.push(status(error, Severity::Danger));
        }
        panel.into()
    }

    fn edit_folder<'a>(&'a self, folder: &'a FolderView, enabled: bool) -> Element<'a, Message> {
        let controls = &self.folder_controls;
        let mut form = column![
            text(&folder.name).size(14),
            pref("收藏", folder.favorite, enabled, |value| {
                FolderPreferences {
                    favorite: Some(value),
                    ..FolderPreferences::default()
                }
            }),
            pref("按会话显示", folder.threaded, enabled, |value| {
                FolderPreferences {
                    threaded: Some(value),
                    ..FolderPreferences::default()
                }
            }),
            pref(
                "纳入全局搜索",
                folder.search_enabled,
                enabled,
                |value| FolderPreferences {
                    search_enabled: Some(value),
                    ..FolderPreferences::default()
                }
            ),
        ]
        .spacing(4);
        if folder.role == FolderRole::Other {
            let mut parents = vec![ParentChoice {
                id: None,
                name: "根目录".to_owned(),
            }];
            parents.extend(
                self.folders
                    .iter()
                    .filter(|row| row.id != folder.id)
                    .map(|row| ParentChoice {
                        id: Some(row.id.clone()),
                        name: row.name.clone(),
                    }),
            );
            let selected = parents
                .iter()
                .find(|parent| parent.id == folder.parent_id)
                .cloned();
            form = form
                .push(path_editor(controls, enabled, "文件夹路径"))
                .push(
                    pick_list(parents, selected, |parent| {
                        Message::FolderControl(Action::SetParent(parent.id))
                    })
                    .width(Length::Fill),
                )
                .push(if controls.deleting {
                    column![
                        text("确认删除空文件夹？").size(12),
                        control("确认删除", enabled.then_some(Action::Delete))
                    ]
                } else {
                    column![control("删除", enabled.then_some(Action::ConfirmDelete))]
                });
        } else {
            form = form.push(control("关闭", enabled.then_some(Action::Cancel)));
        }
        form.into()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ParentChoice {
    id: Option<String>,
    name: String,
}
impl std::fmt::Display for ParentChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

fn control(label: &str, action: Option<Action>) -> iced::widget::Button<'_, Message> {
    button(text(label).size(12))
        .style(theme::ghost_button)
        .on_press_maybe(action.map(Message::FolderControl))
}

fn path_editor<'a>(
    state: &'a Controls,
    enabled: bool,
    placeholder: &'a str,
) -> Element<'a, Message> {
    column![
        text_input(placeholder, &state.path)
            .on_input(|path| Message::FolderControl(Action::Input(path))),
        row![
            control(
                "保存",
                (enabled && !state.path.trim().is_empty()).then_some(Action::SavePath)
            ),
            control("取消", enabled.then_some(Action::Cancel))
        ]
        .spacing(4),
    ]
    .spacing(4)
    .into()
}

fn pref(
    label: &str,
    checked: bool,
    enabled: bool,
    patch: fn(bool) -> FolderPreferences,
) -> Element<'_, Message> {
    let check = checkbox(checked).label(label).size(12);
    if enabled {
        check
            .on_toggle(move |value| Message::FolderControl(Action::Preferences(patch(value))))
            .into()
    } else {
        check.into()
    }
}

fn depth(folders: &[FolderView], folder: &FolderView) -> usize {
    let mut parent = folder.parent_id.as_deref();
    let mut levels = 0;
    while let Some(id) = parent {
        let Some(row) = folders.iter().find(|row| row.id == id) else {
            break;
        };
        if levels >= folders.len() {
            return 0;
        }
        levels += 1;
        parent = row.parent_id.as_deref();
    }
    levels
}
