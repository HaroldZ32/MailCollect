use iced::{
    Element, Task,
    widget::{button, checkbox, column, pick_list, row, text},
};
use mc_shared::security::{KeyList, KeyScheme, KeyView, OutgoingSecurity, RecipientKey};

use super::{ComposerPage, Message, split_recipients};

#[derive(Debug, Clone)]
pub enum Event {
    Scheme(Option<KeyScheme>),
    Keys(KeyScheme, Result<KeyList, String>),
    Sign(Option<String>),
    Encrypt(bool),
    Recipient(String, Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Choice {
    id: Option<String>,
    label: String,
}
impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

impl ComposerPage {
    pub(super) fn load_keys(&self, scheme: KeyScheme) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        Task::perform(
            async move {
                client
                    .get_json(&format!("/api/keys/{}", scheme.as_str()))
                    .await
                    .map_err(|err| err.to_string())
            },
            move |result| Message::Security(Event::Keys(scheme, result)),
        )
    }

    pub(super) fn update_security(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Scheme(scheme) => {
                self.security_keys.clear();
                self.security = scheme.map(|scheme| OutgoingSecurity {
                    scheme,
                    sign_key_id: None,
                    encrypt: false,
                    recipient_keys: vec![],
                });
                return Task::batch([
                    self.edited(),
                    scheme.map_or_else(Task::none, |scheme| self.load_keys(scheme)),
                ]);
            }
            Event::Keys(scheme, result) => {
                if self
                    .security
                    .as_ref()
                    .is_some_and(|current| current.scheme == scheme)
                {
                    match result {
                        Ok(list) => self.security_keys = list.items,
                        Err(err) => self.fail(err),
                    }
                }
                return Task::none();
            }
            Event::Sign(id) => {
                if let Some(settings) = &mut self.security {
                    settings.sign_key_id = id;
                }
            }
            Event::Encrypt(value) => {
                if let Some(settings) = &mut self.security {
                    settings.encrypt = value;
                }
            }
            Event::Recipient(email, id) => {
                if let Some(settings) = &mut self.security {
                    settings.recipient_keys.retain(|key| key.email != email);
                    if let Some(key_id) = id {
                        settings.recipient_keys.push(RecipientKey { email, key_id });
                    }
                }
            }
        }
        self.edited()
    }

    pub(super) fn security_panel(&self) -> Element<'_, Message> {
        let scheme = self.security.as_ref().map(|value| value.scheme);
        let choose = |value, label| button(label).on_press(Message::Security(Event::Scheme(value)));
        let mut section = column![
            row![
                text("邮件保护"),
                choose(None, "关闭"),
                choose(Some(KeyScheme::Pgp), "OpenPGP"),
                choose(Some(KeyScheme::Smime), "S/MIME")
            ]
            .spacing(8)
        ]
        .spacing(8);
        let Some(settings) = &self.security else {
            return section.into();
        };
        let account = self
            .accounts
            .iter()
            .find(|a| Some(&a.id) == self.account_id.as_ref())
            .map(|account| account.email.to_ascii_lowercase());
        let sign = options(
            "不签名",
            self.security_keys.iter().filter(|key| {
                key.has_private
                    && key.can_sign
                    && account
                        .as_ref()
                        .is_some_and(|email| key.identity.contains(email))
            }),
        );
        let selected = sign
            .iter()
            .find(|choice| choice.id == settings.sign_key_id)
            .cloned();
        let title = if scheme == Some(KeyScheme::Pgp) {
            "OpenPGP"
        } else {
            "S/MIME"
        };
        section = section.push(
            row![
                text(title),
                pick_list(sign, selected, |value: Choice| Message::Security(
                    Event::Sign(value.id)
                )),
                checkbox(settings.encrypt)
                    .label("加密给所有收件人")
                    .on_toggle(|value| Message::Security(Event::Encrypt(value)))
            ]
            .spacing(8),
        );
        if settings.encrypt {
            let mut addresses = split_recipients(&self.to);
            addresses.extend(split_recipients(&self.cc));
            addresses.extend(split_recipients(&self.bcc));
            addresses
                .iter_mut()
                .for_each(|email| email.make_ascii_lowercase());
            addresses.sort_unstable();
            addresses.dedup();
            for email in addresses {
                let choices = options(
                    "自动选择唯一密钥",
                    self.security_keys
                        .iter()
                        .filter(|key| key.can_encrypt && key.identity.contains(&email)),
                );
                let selected_id = settings
                    .recipient_keys
                    .iter()
                    .find(|item| item.email == email)
                    .map(|item| &item.key_id);
                let selected = choices
                    .iter()
                    .find(|choice| choice.id.as_ref() == selected_id)
                    .cloned();
                section = section.push(
                    row![
                        text(email.clone()),
                        pick_list(choices, selected, move |choice: Choice| Message::Security(
                            Event::Recipient(email.clone(), choice.id)
                        ))
                    ]
                    .spacing(8),
                );
            }
        }
        section.into()
    }

    pub(super) fn outgoing_security(&self) -> Option<OutgoingSecurity> {
        self.security
            .clone()
            .filter(|settings| settings.encrypt || settings.sign_key_id.is_some())
            .map(|mut settings| {
                if settings.encrypt {
                    let addresses = [&self.to, &self.cc, &self.bcc]
                        .into_iter()
                        .flat_map(|line| split_recipients(line))
                        .collect::<Vec<_>>();
                    settings.recipient_keys.retain(|key| {
                        addresses
                            .iter()
                            .any(|address| address.eq_ignore_ascii_case(&key.email))
                    });
                } else {
                    settings.recipient_keys.clear();
                }
                settings
            })
    }
}

fn options<'a>(empty: &str, keys: impl Iterator<Item = &'a KeyView>) -> Vec<Choice> {
    std::iter::once(Choice {
        id: None,
        label: empty.to_owned(),
    })
    .chain(keys.map(|key| Choice {
        id: Some(key.id.clone()),
        label: format!(
            "{} · {}",
            key.label,
            &key.fingerprint[key.fingerprint.len().saturating_sub(12)..]
        ),
    }))
    .collect()
}
