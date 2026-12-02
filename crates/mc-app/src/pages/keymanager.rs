//! Key manager page.
mod actions;

use crate::{net::ApiClient, theme::TOKENS};
use iced::{
    Element, Length, Task,
    widget::{button, checkbox, column, row, scrollable, text, text_input},
};
use mc_shared::security::{KeyList, KeyScheme, KeyView};
use zeroize::Zeroizing;

#[derive(Clone, Copy)]
pub enum Action {
    Generate,
    Import,
    Unlock,
    Lock,
    Public,
    Private,
    Delete,
}

#[derive(Clone)]
pub enum Message {
    Scheme(KeyScheme),
    Loaded(KeyScheme, Result<KeyList, String>),
    Select(String),
    Label(String),
    Email(String),
    File(String),
    Password(String),
    EncodedPassword(bool),
    Destination(String),
    Run(Action),
    ConfirmDelete,
    Done(Result<(), String>),
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key manager message")
    }
}

pub struct KeyManager {
    client: Option<ApiClient>,
    scheme: KeyScheme,
    items: Vec<KeyView>,
    selected: Option<String>,
    label: String,
    email: String,
    file: String,
    password: Zeroizing<String>,
    encoded_password: bool,
    destination: String,
    busy: bool,
    confirm: bool,
    notice: Option<Result<(), String>>,
}

impl KeyManager {
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            scheme: KeyScheme::Pgp,
            items: vec![],
            selected: None,
            label: String::new(),
            email: String::new(),
            file: String::new(),
            password: Zeroizing::new(String::new()),
            encoded_password: false,
            destination: String::new(),
            busy: false,
            confirm: false,
            notice: None,
        }
    }

    pub fn clear_secret(&mut self) {
        self.password = Zeroizing::new(String::new());
    }

    pub fn load(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        let scheme = self.scheme;
        Task::perform(
            async move {
                client
                    .get_json(&format!("/api/keys/{}", scheme.as_str()))
                    .await
                    .map_err(|err| err.to_string())
            },
            move |res| Message::Loaded(scheme, res),
        )
    }

    pub fn update(&mut self, event: Message) -> Task<Message> {
        match event {
            Message::Scheme(scheme) => {
                self.scheme = scheme;
                self.items.clear();
                self.selected = None;
                self.confirm = false;
                self.clear_secret();
                return self.load();
            }
            Message::Loaded(scheme, result) if scheme == self.scheme => match result {
                Ok(list) => self.items = list.items,
                Err(err) => self.notice = Some(Err(err)),
            },
            Message::Loaded(..) => {}
            Message::Select(id) => {
                self.selected = Some(id);
                self.confirm = false;
                self.clear_secret();
            }
            Message::Label(value) => self.label = value,
            Message::Email(value) => self.email = value,
            Message::File(value) => self.file = value,
            Message::Destination(value) => self.destination = value,
            Message::Password(value) => self.password = Zeroizing::new(value),
            Message::EncodedPassword(value) => {
                self.clear_secret();
                self.encoded_password = value;
            }
            Message::ConfirmDelete => self.confirm = !self.confirm,
            Message::Done(result) => {
                self.busy = false;
                self.notice = Some(result);
                return self.load();
            }
            Message::Run(action) => return self.run(action),
        }
        Task::none()
    }

    pub fn view(&self) -> Element<'_, Message> {
        let mut list = column![
            row![
                button("OpenPGP").on_press(Message::Scheme(KeyScheme::Pgp)),
                button("S/MIME").on_press(Message::Scheme(KeyScheme::Smime))
            ]
            .spacing(8)
        ]
        .spacing(10);
        if self.items.is_empty() {
            list = list.push(text("此方案暂无密钥"));
        }
        for key in &self.items {
            let label = if self.selected.as_deref() == Some(&key.id) {
                format!("✓ {}", key.label)
            } else {
                key.label.clone()
            };
            list = list.push(button(text(label)).on_press(Message::Select(key.id.clone())));
        }
        let enabled = self.client.is_some() && !self.busy;
        let password = !self.password.is_empty();
        let mut panel = column![
            text("导入或生成").size(18),
            text_input("密钥文件路径", &self.file).on_input(Message::File),
            text_input(
                if self.encoded_password {
                    "带双引号的 JSON 字符串"
                } else {
                    "口令"
                },
                &self.password
            )
            .secure(true)
            .on_input(Message::Password),
            checkbox(self.encoded_password)
                .label("用 JSON 输入特殊字符")
                .on_toggle(Message::EncodedPassword),
            button("导入文件").on_press_maybe(
                (enabled && !self.file.is_empty()).then_some(Message::Run(Action::Import))
            )
        ]
        .spacing(10);
        if self.scheme == KeyScheme::Pgp {
            panel = panel
                .push(
                    row![
                        text_input("名称", &self.label).on_input(Message::Label),
                        text_input("邮箱", &self.email).on_input(Message::Email)
                    ]
                    .spacing(8),
                )
                .push(
                    button("生成 OpenPGP 密钥").on_press_maybe(
                        (enabled && password && !self.label.is_empty() && !self.email.is_empty())
                            .then_some(Message::Run(Action::Generate)),
                    ),
                );
        }
        if let Some(key) = self
            .items
            .iter()
            .find(|key| self.selected.as_deref() == Some(&key.id))
        {
            let private = enabled && key.has_private;
            panel = panel
                .push(text(&key.label).size(18))
                .push(text(key.identity.join(", ")))
                .push(text(&key.fingerprint).size(13))
                .push(text(format!(
                    "{} · {} · {}",
                    if key.has_private {
                        "含私钥"
                    } else {
                        "公钥"
                    },
                    if key.can_sign {
                        "可签名"
                    } else {
                        "不可签名"
                    },
                    if key.can_encrypt {
                        "可加密"
                    } else {
                        "不可加密"
                    }
                )))
                .push(text_input("导出文件路径", &self.destination).on_input(Message::Destination))
                .push(
                    row![
                        button("导出公钥").on_press_maybe(
                            (enabled && !self.destination.is_empty())
                                .then_some(Message::Run(Action::Public))
                        ),
                        button("解锁").on_press_maybe(
                            (private && password).then_some(Message::Run(Action::Unlock))
                        ),
                        button("锁定")
                            .on_press_maybe(private.then_some(Message::Run(Action::Lock))),
                        button("加密导出私钥").on_press_maybe(
                            (private && password && !self.destination.is_empty())
                                .then_some(Message::Run(Action::Private))
                        )
                    ]
                    .spacing(8),
                )
                .push(
                    button(if self.confirm {
                        "确认删除密钥"
                    } else {
                        "删除密钥"
                    })
                    .on_press_maybe(enabled.then_some(if self.confirm {
                        Message::Run(Action::Delete)
                    } else {
                        Message::ConfirmDelete
                    })),
                );
        }
        if self.busy {
            panel = panel.push(text("正在处理…"));
        }
        if let Some(result) = &self.notice {
            panel = panel.push(match result {
                Ok(()) => text("操作完成").color(TOKENS.text_muted),
                Err(err) => text(err).color(TOKENS.text),
            });
        }
        scrollable(
            row![
                list.width(Length::FillPortion(1)),
                panel.width(Length::FillPortion(2))
            ]
            .spacing(22)
            .padding(16),
        )
        .into()
    }
}
