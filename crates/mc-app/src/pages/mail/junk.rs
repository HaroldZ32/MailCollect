use iced::{Element, Task, widget::button};
use serde::Deserialize;
use serde_json::json;

use super::{Mailbox, Message, message_path};
use crate::{
    net::{ApiClient, NetError, path_segment},
    theme::{self, Severity},
};

#[derive(Debug, Clone)]
pub enum Action {
    Mark {
        id: String,
        is_junk: bool,
    },
    Block {
        id: String,
        account: String,
        email: String,
        blocked: bool,
    },
}

impl Action {
    fn id(&self) -> &str {
        match self {
            Self::Mark { id, .. } | Self::Block { id, .. } => id,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    ok: bool,
    warning: Option<String>,
    folder: Option<String>,
    is_junk: Option<bool>,
}

async fn send(client: ApiClient, action: Action) -> Result<Receipt, NetError> {
    match action {
        Action::Mark { id, is_junk } => {
            client
                .patch_json(
                    &format!("{}/spam", message_path(&id)),
                    &json!({"isJunk": is_junk}),
                )
                .await
        }
        Action::Block {
            account,
            email,
            blocked: true,
            ..
        } => {
            client
                .post_json(
                    "/api/senders/block",
                    &json!({"accountId": account, "email": email}),
                )
                .await
        }
        Action::Block {
            account,
            email,
            blocked: false,
            ..
        } => {
            client
                .delete_json(&format!(
                    "/api/senders/block?accountId={}&email={}",
                    path_segment(&account),
                    path_segment(&email)
                ))
                .await
        }
    }
}

pub(super) fn mark_button(id: String, is_junk: bool, busy: bool) -> Element<'static, Message> {
    button(if is_junk {
        "不是垃圾"
    } else {
        "垃圾邮件"
    })
    .style(theme::ghost_button)
    .on_press_maybe((!busy).then_some(Message::Junk(Action::Mark {
        id,
        is_junk: !is_junk,
    })))
    .into()
}

impl Mailbox {
    pub(super) fn begin_junk(&mut self, action: Action) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        if !self.junk_pending.insert(action.id().to_owned()) {
            return Task::none();
        }
        self.read_notice = None;
        Task::perform(send(client, action.clone()), move |result| {
            Message::JunkFinished(action.clone(), result)
        })
    }

    pub(super) fn finish_junk(
        &mut self,
        action: Action,
        result: Result<Receipt, NetError>,
    ) -> Task<Message> {
        let id = action.id();
        self.junk_pending.remove(id);
        let result = match result {
            Ok(result) if result.ok => result,
            outcome => {
                let error = outcome.err().map_or_else(
                    || "服务器未确认垃圾邮件设置".to_owned(),
                    |error| error.to_string(),
                );
                self.read_notice = Some((id.to_owned(), (Severity::Danger, error)));
                return Task::none();
            }
        };
        match action {
            Action::Mark { ref id, .. } => {
                if let (Some(is_junk), Some(folder)) = (result.is_junk, result.folder) {
                    self.reader.confirm_junk(id, is_junk, folder);
                }
                self.read_notice = result
                    .warning
                    .map(|warning| (id.clone(), (Severity::Warning, warning)));
                Task::batch([self.load_folders(), self.refresh_page()])
            }
            Action::Block {
                ref id, blocked, ..
            } => {
                self.reader.confirm_block(id, blocked);
                self.read_notice = Some((
                    id.clone(),
                    (
                        Severity::Success,
                        if blocked {
                            "已阻止此账号中的发件人"
                        } else {
                            "已解除阻止"
                        }
                        .to_owned(),
                    ),
                ));
                Task::none()
            }
        }
    }
}
