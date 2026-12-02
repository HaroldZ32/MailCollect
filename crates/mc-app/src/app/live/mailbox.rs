use super::*;

impl Live {
    pub(super) fn mailbox_message(message: mail::Message) -> Message {
        Message::Mailbox(Box::new(message))
    }

    pub(super) fn mailbox_destination(&mut self, toasts: &mut ToastQueue) -> Option<Page> {
        match self.mailbox.next_event()? {
            mail::MailboxEvent::OpenInbox => Some(Page::Inbox),
            mail::MailboxEvent::OpenReader => Some(Page::Reader),
            mail::MailboxEvent::Compose(request) => self.open_composer(request, toasts),
            mail::MailboxEvent::Print { .. } => None,
        }
    }

    fn open_composer(
        &mut self,
        request: reader::ComposeRequest,
        toasts: &mut ToastQueue,
    ) -> Option<Page> {
        if self.composer.has_unsaved_work() {
            toasts.push(Severity::Warning, "请先保存当前草稿", None);
            return None;
        }
        let client = self.client.clone();
        let mut editor = match request.mode {
            reader::ComposeKind::Reply | reader::ComposeKind::ReplyAll => {
                composer::ComposerPage::reply(client, request.account_id, &request.source)
            }
            reader::ComposeKind::Forward => {
                composer::ComposerPage::forward(client, request.account_id, &request.source)
            }
        };
        editor.set_reply_recipients(&request.to, &request.cc);
        self.composer.replace_editor(editor);
        self.composer_epoch = self.composer_epoch.wrapping_add(1);
        Some(Page::Composer)
    }

    pub(in crate::app) fn mail_key(
        &mut self,
        page: Page,
        command: crate::keymap::Command,
        toasts: &mut ToastQueue,
    ) -> (Task<ShellMessage>, Option<Page>) {
        use crate::keymap::Command;
        let task = match (page, command) {
            (Page::Inbox | Page::Reader, Command::Compose) => {
                return (Task::none(), Some(Page::Composer));
            }
            (Page::Inbox, Command::Search) => {
                return (iced::widget::operation::focus(mail::search_id()), None);
            }
            (Page::Reader, Command::Reply) => {
                self.mailbox
                    .update(mail::Message::Reader(reader::Message::Compose(
                        reader::ComposeKind::Reply,
                    )))
            }
            (Page::Inbox, Command::Open) => self.mailbox.open_keyboard_target(),
            (Page::Inbox | Page::Reader, Command::NextUnread) => self.mailbox.open_next_unread(),
            (Page::Inbox, Command::Archive) => self.mailbox.archive_selected(),
            (Page::Inbox | Page::Reader, Command::Clear) => self.mailbox.clear_quick(),
            _ => Task::none(),
        };
        let session = self.session;
        (
            task.map(move |message| Self::wrap(session, Self::mailbox_message(message))),
            self.mailbox_destination(toasts),
        )
    }

    pub(super) fn forward_mail_event(&mut self, event: &ServerEvent) -> Task<ShellMessage> {
        let session = self.session;
        self.mailbox
            .on_server_event(event)
            .map(move |message| Self::wrap(session, Self::mailbox_message(message)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_shared::domain::ComposeMode;

    #[test]
    fn reader_handoffs_open_the_composer_with_the_original_context() {
        let mut live = Live::new(true, false);
        let mut toasts = ToastQueue::new();
        let source = composer::SourceMessage {
            email_id: "mail-1".to_owned(),
            from: "Sender <sender@example.test>".to_owned(),
            subject: "Meeting".to_owned(),
            sent_at: None,
            body_text: "Discuss the proposal".to_owned(),
        };
        for (mode, compose_mode, subject) in [
            (
                reader::ComposeKind::Reply,
                ComposeMode::Reply,
                "Re: Meeting",
            ),
            (
                reader::ComposeKind::ReplyAll,
                ComposeMode::Reply,
                "Re: Meeting",
            ),
            (
                reader::ComposeKind::Forward,
                ComposeMode::Forward,
                "Fwd: Meeting",
            ),
        ] {
            let previous_epoch = live.composer_epoch;
            let route = live.open_composer(
                reader::ComposeRequest {
                    mode,
                    account_id: "account-1".to_owned(),
                    source: source.clone(),
                    to: vec!["sender@example.test".to_owned()],
                    cc: vec!["review@example.test".to_owned()],
                },
                &mut toasts,
            );
            assert_eq!(route, Some(Page::Composer));
            assert_eq!(live.composer.mode(), compose_mode);
            assert_eq!(live.composer.subject(), subject);
            assert_eq!(live.composer.account_id(), Some("account-1"));
            assert!(live.composer.body_text().contains("Discuss the proposal"));
            let _ = live.update(
                Page::Composer,
                Message::Composer(
                    previous_epoch,
                    composer::Message::SubjectChanged("stale".to_owned()),
                ),
                &mut toasts,
            );
            assert_eq!(live.composer.subject(), subject);
        }
    }
}
