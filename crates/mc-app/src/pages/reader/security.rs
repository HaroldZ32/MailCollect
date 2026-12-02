use super::{DetailState, Message, OpenMessage, Reader};
use crate::net::{ApiClient, NetError, path_segment};
use iced::{
    Element, Task,
    widget::{button, row, text},
};
use mc_shared::security::{Encryption, MailScheme, OpenSecurityResponse, Signature};

pub(super) fn endpoint(id: &str) -> String {
    format!("/api/messages/{}/security", path_segment(id))
}

impl Reader {
    pub(super) fn check_security(&self, client: ApiClient, id: &str) -> Task<Message> {
        let path = endpoint(id);
        let revision = self.revision;
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::SecurityStatus(revision, result)
        })
    }
    pub(super) fn open_security(&self, client: Option<ApiClient>) -> Task<Message> {
        let (Some(client), Some(id)) = (client, self.id()) else {
            return Task::none();
        };
        let path = format!("{}/open", endpoint(id));
        let revision = self.revision;
        Task::perform(
            async move { client.post_json(&path, &serde_json::json!({})).await },
            move |result| Message::SecurityOpened(revision, result.map(Box::new)),
        )
    }
    pub(super) fn finish_security(&mut self, result: Result<Box<OpenSecurityResponse>, NetError>) {
        match result {
            Ok(opened) => {
                self.security = Some(opened.security);
                if let (Some(body), DetailState::Ready(current)) = (opened.body, &mut self.detail) {
                    if self.security_original.is_none() {
                        self.security_original = Some(current.detail.clone());
                    }
                    current.detail.body = body;
                    current.detail.attachments = opened.attachments;
                    self.detail = DetailState::Ready(OpenMessage::new(current.detail.clone()));
                }
            }
            Err(error) => {
                self.save_notice = Some((crate::theme::Severity::Danger, error.to_string()))
            }
        }
    }
    pub(super) fn clear_decrypted(&mut self) {
        if let Some(original) = self.security_original.take() {
            self.detail = DetailState::Ready(OpenMessage::new(original));
        }
        self.attachment = None;
        self.security = None;
    }
    pub(super) fn security_view(&self) -> Option<Element<'_, Message>> {
        let state = self.security.as_ref()?;
        let scheme = match state.scheme {
            MailScheme::None => return None,
            MailScheme::Pgp => "OpenPGP",
            MailScheme::Smime => "S/MIME",
        };
        let sig = match state.signature {
            Signature::Unsigned => "未签名",
            Signature::Valid => "签名有效",
            Signature::Invalid => "签名无效",
            Signature::UnknownSigner => "未知签名人",
            Signature::RejectedAlgorithm => "签名算法已拒绝",
        };
        let encryption = match state.encryption {
            Encryption::None => "未加密",
            Encryption::Locked => "已锁定",
            Encryption::Decrypted => "已解密",
            Encryption::MissingKey => "缺少私钥",
            Encryption::Failed => "解密失败",
        };
        let mut line = row![text(format!("{scheme} · {sig} · {encryption}"))].spacing(8);
        if state.encryption != Encryption::None && state.encryption != Encryption::Decrypted {
            line = line.push(button("打开受保护邮件").on_press(Message::OpenSecurity));
        }
        if let Some(fingerprint) = &state.signer_fingerprint {
            line = line.push(text(fingerprint).size(12));
        }
        Some(line.into())
    }
}
