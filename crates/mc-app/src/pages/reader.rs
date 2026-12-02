//! Native message reader, reply handoffs and explicit attachment saves.

use crate::themes::render::{text, text_input};
use std::path::{Path, PathBuf};

use iced::widget::{button, column, container, row, scrollable};
use iced::{Element, Length, Task};
use mc_shared::api::MessageDetailResponse;
use mc_shared::domain::{AttachmentMeta, RawEmail};
use tokio::io::AsyncWriteExt;

use crate::components::rich_text::{self, BodyText};
use crate::net::{ApiClient, NetError, path_segment};
use crate::pages::composer::SourceMessage;
use crate::pages::mail::{message_path, status};
use crate::theme::{self, Severity};

mod remote;
mod security;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeKind {
    Reply,
    ReplyAll,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeRequest {
    pub mode: ComposeKind,
    pub account_id: String,
    pub source: SourceMessage,
    pub to: Vec<String>,
    pub cc: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BodyMode {
    #[default]
    Html,
    Plain,
}

#[derive(Debug, Clone)]
pub enum Message {
    Remote(remote::Message),
    Back,
    Print,
    Retry,
    SecurityStatus(u64, Result<mc_shared::security::MailSecurity, NetError>),
    OpenSecurity,
    SecurityExpired(u64),
    SecurityOpened(
        u64,
        Result<Box<mc_shared::security::OpenSecurityResponse>, NetError>,
    ),
    Loaded(u64, Result<Box<MessageDetailResponse>, NetError>),
    Format(BodyMode),
    ToggleQuote,
    SetRead(bool),
    SetJunk(bool),
    BlockSender(bool),
    Compose(ComposeKind),
    ChooseAttachment(String),
    AttachmentPath(String),
    CancelAttachment,
    SaveAttachment,
    AttachmentSaved(u64, Result<(), SaveError>),
}

pub(super) enum Effect {
    Back,
    Compose(ComposeRequest),
    Print { id: String, subject: String },
    Read(String, bool),
    Junk(super::mail::junk::Action),
}

struct OpenMessage {
    detail: Box<MessageDetailResponse>,
    plain: BodyText,
    html: Option<BodyText>,
}

impl OpenMessage {
    fn new(detail: Box<MessageDetailResponse>) -> Self {
        Self {
            plain: BodyText::plain(&detail.body.text),
            html: detail
                .body
                .html
                .as_deref()
                .filter(|html| !html.trim().is_empty())
                .map(BodyText::html),
            detail,
        }
    }

    fn body(&self, mode: BodyMode) -> &BodyText {
        match mode {
            BodyMode::Html => self.html.as_ref().unwrap_or(&self.plain),
            BodyMode::Plain => &self.plain,
        }
    }
}

#[derive(Default)]
enum DetailState {
    #[default]
    Empty,
    Loading,
    Failed(NetError),
    Ready(OpenMessage),
}

struct AttachmentSave {
    meta: AttachmentMeta,
    path: String,
    pending: bool,
}

#[derive(Default)]
pub(super) struct Reader {
    id: Option<String>,
    local_eml: bool,
    revision: u64,
    detail: DetailState,
    mode: BodyMode,
    quote_open: bool,
    attachment: Option<AttachmentSave>,
    save_notice: Option<(Severity, String)>,
    remote: remote::Images,
    remote_active: bool,
    security: Option<mc_shared::security::MailSecurity>,
    security_original: Option<Box<MessageDetailResponse>>,
}

impl Reader {
    pub(super) fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub(super) fn thread_id(&self) -> Option<&str> {
        self.open_message()
            .and_then(|opened| opened.detail.message.thread_id.as_deref())
    }

    pub(super) fn account_id(&self) -> Option<&str> {
        self.open_message()
            .map(|opened| opened.detail.message.account_id.as_str())
    }

    pub(super) fn open(
        &mut self,
        id: String,
        client: Option<ApiClient>,
        local_eml: bool,
    ) -> Task<Message> {
        if self.id() == Some(id.as_str())
            && (matches!(self.detail, DetailState::Loading)
                || client.is_none() && matches!(self.detail, DetailState::Ready(_)))
        {
            return Task::none();
        }
        self.revision += 1;
        self.clear_decrypted();
        self.remote.clear();
        self.mode = BodyMode::default();
        self.quote_open = false;
        self.attachment = None;
        self.save_notice = None;
        self.local_eml = local_eml;
        let path = reader_path(&id, local_eml);
        self.id = Some(id);
        let Some(client) = client else {
            self.detail = DetailState::Empty;
            return Task::none();
        };
        self.detail = DetailState::Loading;
        let revision = self.revision;
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Loaded(revision, result)
        })
    }

    pub(super) fn is_current_load(&self, message: &Message) -> bool {
        matches!(message, Message::Loaded(revision, _) if *revision == self.revision)
    }

    pub(super) fn set_remote_active(
        &mut self,
        active: bool,
        client: Option<ApiClient>,
    ) -> Task<Message> {
        if self.remote_active == active {
            return Task::none();
        }
        self.remote_active = active;
        if !active && self.security_original.is_some() {
            self.revision += 1;
            self.clear_decrypted();
        }
        self.refresh_remote(client)
    }

    fn remote_context(&self) -> Option<remote::Context> {
        let opened = self.open_message()?;
        if !self.remote_active || self.mode != BodyMode::Html || opened.html.is_none() {
            return None;
        }
        let message = &opened.detail.message;
        Some(remote::Context {
            account: message.account_id.clone(),
            message: message.id.clone(),
            sender: message.from_email.clone(),
        })
    }

    pub(super) fn refresh_remote(&mut self, client: Option<ApiClient>) -> Task<Message> {
        match (self.remote_context(), client) {
            (Some(context), Some(client)) => {
                self.remote.refresh(client, context).map(Message::Remote)
            }
            _ => {
                self.remote.clear();
                Task::none()
            }
        }
    }

    pub(super) fn remote_revision_changed(
        &mut self,
        client: Option<ApiClient>,
        revision: String,
    ) -> Task<Message> {
        match (self.remote_context(), client) {
            (Some(context), Some(client)) => self
                .remote
                .revision_changed(client, context, revision)
                .map(Message::Remote),
            _ => Task::none(),
        }
    }

    pub(super) fn category_ids(&self) -> &[String] {
        self.open_message()
            .map_or(&[], |message| message.detail.category_ids.as_slice())
    }

    pub(super) fn set_categories(&mut self, id: &str, category_ids: &[String]) {
        if self.id() == Some(id)
            && let DetailState::Ready(message) = &mut self.detail
        {
            message.detail.category_ids.clear();
            message.detail.category_ids.extend_from_slice(category_ids);
        }
    }

    pub(super) fn confirm_junk(&mut self, id: &str, is_junk: bool, folder: String) {
        if let DetailState::Ready(opened) = &mut self.detail
            && opened.detail.message.id == id
        {
            opened.detail.folder = folder;
            opened.detail.is_junk = Some(is_junk);
        }
    }

    pub(super) fn confirm_block(&mut self, id: &str, blocked: bool) {
        if let DetailState::Ready(opened) = &mut self.detail
            && opened.detail.message.id == id
        {
            opened.detail.sender_blocked = Some(blocked);
        }
    }

    pub(super) fn confirm_read(&mut self, id: &str, read: bool) -> Option<(&str, &str)> {
        if self.id() != Some(id) {
            return None;
        }
        let DetailState::Ready(opened) = &mut self.detail else {
            return None;
        };
        if opened.detail.is_read == read {
            return None;
        }
        opened.detail.is_read = read;
        Some((&opened.detail.message.account_id, &opened.detail.folder))
    }

    pub(super) fn update(
        &mut self,
        message: Message,
        client: Option<ApiClient>,
        own_address: Option<&str>,
        profile_addresses: &[String],
    ) -> (Task<Message>, Option<Effect>) {
        let effect = match message {
            Message::Remote(message) => {
                let task = match (self.remote_context(), client) {
                    (Some(context), Some(client)) => self
                        .remote
                        .update(message, client, context)
                        .map(Message::Remote),
                    _ => Task::none(),
                };
                return (task, None);
            }
            Message::Back => {
                self.revision += 1;
                self.clear_decrypted();
                Some(Effect::Back)
            }
            Message::SecurityStatus(revision, Ok(state)) if revision == self.revision => {
                self.security = Some(state);
                None
            }
            Message::OpenSecurity => return (self.open_security(client), None),
            Message::SecurityOpened(revision, result) if revision == self.revision => {
                self.finish_security(result);
                if self.security_original.is_some() {
                    return (
                        Task::perform(
                            tokio::time::sleep(std::time::Duration::from_secs(300)),
                            move |()| Message::SecurityExpired(revision),
                        ),
                        None,
                    );
                }
                None
            }
            Message::SecurityExpired(revision) if revision == self.revision => {
                self.clear_decrypted();
                let status = match (client, self.id()) {
                    (Some(client), Some(id)) => self.check_security(client, id),
                    _ => Task::none(),
                };
                return (status, None);
            }
            Message::SecurityStatus(..)
            | Message::SecurityOpened(..)
            | Message::SecurityExpired(..) => None,
            Message::Print => self.open_message().map(|opened| Effect::Print {
                id: opened.detail.message.id.clone(),
                subject: opened.detail.message.subject.clone(),
            }),
            Message::Retry => {
                let task = self
                    .id
                    .clone()
                    .map_or_else(Task::none, |id| self.open(id, client, self.local_eml));
                return (task, None);
            }
            Message::Loaded(revision, result) if revision == self.revision => {
                let effect = self.finish_load(result);
                let check = match (client.clone(), self.id()) {
                    (Some(client), Some(id)) => self.check_security(client, id),
                    _ => Task::none(),
                };
                return (Task::batch([check, self.refresh_remote(client)]), effect);
            }
            Message::Format(mode) => {
                self.mode = mode;
                self.quote_open = false;
                return (self.refresh_remote(client), None);
            }
            Message::ToggleQuote => {
                self.quote_open = !self.quote_open;
                None
            }
            Message::SetRead(read) => self.id.clone().map(|id| Effect::Read(id, read)),
            Message::SetJunk(is_junk) => self
                .id
                .clone()
                .map(|id| Effect::Junk(super::mail::junk::Action::Mark { id, is_junk })),
            Message::BlockSender(blocked) => self.open_message().map(|open| {
                let message = &open.detail.message;
                Effect::Junk(super::mail::junk::Action::Block {
                    id: message.id.clone(),
                    account: message.account_id.clone(),
                    email: message.from_email.clone(),
                    blocked,
                })
            }),
            Message::Compose(mode) => self.open_message().map(|open| {
                Effect::Compose(compose_request(open, mode, own_address, profile_addresses))
            }),
            Message::ChooseAttachment(id) => {
                self.choose_attachment(&id);
                None
            }
            Message::AttachmentPath(path) => {
                if let Some(save) = self.attachment.as_mut().filter(|save| !save.pending) {
                    save.path = path;
                }
                None
            }
            Message::CancelAttachment => {
                if self.attachment.as_ref().is_some_and(|save| !save.pending) {
                    self.attachment = None;
                }
                None
            }
            Message::SaveAttachment => return (self.save_attachment(client), None),
            Message::AttachmentSaved(revision, result) if revision == self.revision => {
                self.finish_save(result);
                None
            }
            Message::Loaded(..) | Message::AttachmentSaved(..) => None,
        };
        (Task::none(), effect)
    }

    fn finish_load(
        &mut self,
        result: Result<Box<MessageDetailResponse>, NetError>,
    ) -> Option<Effect> {
        match result {
            Ok(detail) => {
                let mark_read =
                    (!detail.is_read).then(|| Effect::Read(detail.message.id.clone(), true));
                self.detail = DetailState::Ready(OpenMessage::new(detail));
                mark_read
            }
            Err(error) => {
                self.detail = DetailState::Failed(error);
                None
            }
        }
    }

    fn open_message(&self) -> Option<&OpenMessage> {
        match &self.detail {
            DetailState::Ready(message) => Some(message),
            DetailState::Empty | DetailState::Loading | DetailState::Failed(_) => None,
        }
    }

    fn choose_attachment(&mut self, id: &str) {
        if self.attachment.as_ref().is_some_and(|save| save.pending) {
            return;
        }
        if let Some(meta) = self
            .open_message()
            .and_then(|open| open.detail.attachments.iter().find(|item| item.id == id))
        {
            self.attachment = Some(AttachmentSave {
                meta: meta.clone(),
                path: String::new(),
                pending: false,
            });
            self.save_notice = None;
        }
    }

    fn save_attachment(&mut self, client: Option<ApiClient>) -> Task<Message> {
        let (Some(id), Some(save), Some(client)) = (&self.id, &mut self.attachment, client) else {
            return Task::none();
        };
        if save.pending {
            return Task::none();
        }
        let path = PathBuf::from(save.path.trim());
        if !path.is_absolute() || path.file_name().is_none() {
            self.finish_save(Err(SaveError::InvalidPath));
            return Task::none();
        }
        let endpoint = format!(
            "{}/attachments/{}",
            if self.security_original.is_some() {
                security::endpoint(id)
            } else {
                reader_path(id, self.local_eml)
            },
            path_segment(&save.meta.id)
        );
        save.pending = true;
        self.save_notice = None;
        let revision = self.revision;
        Task::perform(download_attachment(client, endpoint, path), move |result| {
            Message::AttachmentSaved(revision, result)
        })
    }

    fn finish_save(&mut self, result: Result<(), SaveError>) {
        if let Some(save) = &mut self.attachment {
            save.pending = false;
        }
        self.save_notice = Some(match result {
            Ok(()) => {
                self.attachment = None;
                (Severity::Success, "附件已保存。".to_owned())
            }
            Err(error) => (Severity::Danger, error.to_string()),
        });
    }
}

impl Reader {
    pub(super) fn view<'a>(
        &'a self,
        online: bool,
        pending: bool,
        read_notice: Option<&'a (Severity, String)>,
        broadcast: bool,
        junk_busy: bool,
    ) -> Element<'a, Message> {
        let mut page = column![
            button("返回收件箱")
                .style(theme::ghost_button)
                .on_press(Message::Back)
        ]
        .spacing(12)
        .height(Length::Fill);
        if !online {
            page = page.push(status("离线 · 可查看已经加载的正文", Severity::Warning));
        }
        if let Some((severity, label)) = read_notice {
            page = page.push(status(label, *severity));
        }
        let content = match &self.detail {
            DetailState::Empty => text("从收件箱选择一封邮件查看正文。")
                .size(theme::text_size(17.0))
                .into(),
            DetailState::Loading => text("正在加载邮件正文…")
                .size(theme::text_size(17.0))
                .into(),
            DetailState::Failed(error) => column![
                text(error.to_string()).color(theme::tokens().danger),
                button("重试")
                    .style(theme::ghost_button)
                    .on_press(Message::Retry)
            ]
            .spacing(8)
            .into(),
            DetailState::Ready(opened) => self.message_view(opened, pending, broadcast, junk_busy),
        };
        // Use the column's tag-aware reconciliation when loading text becomes a scrollable.
        page.push(content).into()
    }

    fn message_view<'a>(
        &'a self,
        opened: &'a OpenMessage,
        pending: bool,
        broadcast: bool,
        junk_busy: bool,
    ) -> Element<'a, Message> {
        let mail = &opened.detail.message;
        let subject = if mail.subject.trim().is_empty() {
            "（无主题）"
        } else {
            &mail.subject
        };
        let body = opened.body(self.mode);
        let is_read = opened.detail.is_read;
        let mut view = column![
            text(subject).size(theme::text_size(22.0)),
            text(format!("发件人 · {}", sender_label(mail))).size(theme::text_size(14.0)),
            text(format!(
                "{} · {}",
                read_date(&mail.sent_at),
                if is_read { "已读" } else { "未读" }
            ))
            .size(theme::text_size(13.0))
            .color(theme::tokens().text_muted),
            actions(is_read, pending),
        ]
        .spacing(8)
        .width(Length::Fill);
        if let Some(security) = self.security_view() {
            view = view.push(security);
        }
        let mut junk_actions = row![].spacing(8);
        if let Some(is_junk) = opened.detail.is_junk {
            junk_actions = junk_actions.push(
                button(if is_junk {
                    "不是垃圾"
                } else {
                    "垃圾邮件"
                })
                .style(theme::ghost_button)
                .on_press_maybe((!junk_busy).then_some(Message::SetJunk(!is_junk))),
            );
        }
        if let Some(blocked) = opened.detail.sender_blocked {
            junk_actions = junk_actions.push(
                button(if blocked {
                    "解除阻止"
                } else {
                    "阻止发件人"
                })
                .style(theme::ghost_button)
                .on_press_maybe((!junk_busy).then_some(Message::BlockSender(!blocked))),
            );
        }
        if opened.detail.is_junk.is_some() || opened.detail.sender_blocked.is_some() {
            view = view.push(junk_actions);
        }
        if broadcast {
            view = view.push(
                text("群发邮件")
                    .size(theme::text_size(13.0))
                    .color(theme::tokens().iris),
            );
        }
        if !mail.to.is_empty() {
            view = view.push(
                text(format!("收件人 · {}", mail.to.join(", "))).size(theme::text_size(13.0)),
            );
        }
        if !mail.cc.is_empty() {
            view = view
                .push(text(format!("抄送 · {}", mail.cc.join(", "))).size(theme::text_size(13.0)));
        }
        if opened.html.is_some() {
            view = view
                .push(
                    row![
                        format_button("HTML 安全视图", BodyMode::Html, self.mode),
                        format_button("纯文本", BodyMode::Plain, self.mode),
                    ]
                    .spacing(8),
                )
                .push(status(self.remote.label(), Severity::Info));
        }
        let main = if body.main.is_empty() {
            if self.mode == BodyMode::Html
                && body.quoted.is_empty()
                && !opened.plain.main.is_empty()
            {
                opened.plain.main.as_str()
            } else if body.quoted.is_empty() {
                "暂无可显示的正文。"
            } else {
                ""
            }
        } else {
            body.main.as_str()
        };
        if !main.is_empty() {
            view = view.push(rich_text::view(main, false));
        }
        if !body.quoted.is_empty() {
            view = view.push(
                button(if self.quote_open {
                    "收起引文"
                } else {
                    "展开引文"
                })
                .style(theme::ghost_button)
                .on_press(Message::ToggleQuote),
            );
            if self.quote_open {
                view = view.push(
                    container(rich_text::view(&body.quoted, true))
                        .padding(12)
                        .style(theme::sunken_style),
                );
            }
        }
        if let Some(context) = self.remote_context() {
            view = view.push(self.remote.view(&context));
        }
        view = view.push(self.attachments(&opened.detail.attachments, mail.has_attachments));
        scrollable(view.padding([8, 12]))
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    }

    fn attachments<'a>(
        &'a self,
        attachments: &'a [AttachmentMeta],
        has_attachments: bool,
    ) -> Element<'a, Message> {
        let mut panel = column![].spacing(8);
        if !attachments.is_empty() {
            panel = panel.push(text("附件").size(theme::text_size(17.0)));
        }
        if attachments.is_empty() && has_attachments {
            panel = panel.push(status(
                "附件暂不可用，可重新打开邮件后重试。",
                Severity::Warning,
            ));
        }
        for item in attachments {
            panel = panel.push(
                row![
                    text(format!("{} · {} B", item.filename, item.size)).width(Length::Fill),
                    button("另存为").style(theme::ghost_button).on_press_maybe(
                        (!self.attachment.as_ref().is_some_and(|save| save.pending))
                            .then(|| Message::ChooseAttachment(item.id.clone()))
                    ),
                ]
                .spacing(8)
                .align_y(iced::Center),
            );
        }
        if let Some(save) = &self.attachment {
            let input = text_input("输入绝对路径（含文件名）", &save.path);
            let input = if save.pending {
                input
            } else {
                input
                    .on_input(Message::AttachmentPath)
                    .on_submit(Message::SaveAttachment)
            };
            panel = panel
                .push(
                    text(format!("保存附件 · {}", save.meta.filename)).size(theme::text_size(14.0)),
                )
                .push(
                    row![
                        input,
                        button(if save.pending {
                            "正在保存…"
                        } else {
                            "保存"
                        })
                        .style(theme::primary_button)
                        .on_press_maybe((!save.pending).then_some(Message::SaveAttachment)),
                        button("取消")
                            .style(theme::ghost_button)
                            .on_press_maybe((!save.pending).then_some(Message::CancelAttachment)),
                    ]
                    .spacing(8),
                );
        }
        if let Some((severity, label)) = &self.save_notice {
            panel = panel.push(status(label, *severity));
        }
        panel.into()
    }
}

fn actions(read: bool, pending: bool) -> Element<'static, Message> {
    row![
        button("回复")
            .style(theme::primary_button)
            .on_press(Message::Compose(ComposeKind::Reply)),
        button("回复全部")
            .style(theme::ghost_button)
            .on_press(Message::Compose(ComposeKind::ReplyAll)),
        button("打印预览")
            .style(theme::ghost_button)
            .on_press(Message::Print),
        button("转发")
            .style(theme::ghost_button)
            .on_press(Message::Compose(ComposeKind::Forward)),
        button(if read { "标为未读" } else { "标为已读" })
            .style(theme::ghost_button)
            .on_press_maybe((!pending).then_some(Message::SetRead(!read))),
    ]
    .spacing(8)
    .into()
}

fn format_button(
    label: &'static str,
    mode: BodyMode,
    selected: BodyMode,
) -> Element<'static, Message> {
    button(label)
        .style(move |theme, status| theme::nav_item_style(mode == selected, theme, status))
        .on_press(Message::Format(mode))
        .into()
}

fn read_date(stamp: &str) -> String {
    mc_shared::time::parse_instant(stamp).map_or_else(
        |_| stamp.to_owned(),
        |date| {
            jiff::tz::TimeZone::system()
                .to_datetime(date)
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

fn sender_label(mail: &RawEmail) -> String {
    mail.from_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map_or_else(
            || mail.from_email.clone(),
            |name| format!("{name} <{}>", mail.from_email),
        )
}

fn compose_request(
    opened: &OpenMessage,
    mode: ComposeKind,
    own_address: Option<&str>,
    profile_addresses: &[String],
) -> ComposeRequest {
    let mail = &opened.detail.message;
    let mut to = Vec::new();
    let mut cc = Vec::new();
    match mode {
        ComposeKind::Reply => push_address(&mut to, &mail.from_email, None, &[]),
        ComposeKind::ReplyAll => {
            let reply_to = opened
                .detail
                .reply_to
                .iter()
                .map(String::as_str)
                .filter(|address| normalized_address(address).is_some())
                .collect::<Vec<_>>();
            let sender = [mail.from_email.as_str()];
            let primary = if reply_to.is_empty() {
                sender.as_slice()
            } else {
                &reply_to
            };
            let own: Vec<_> = own_address
                .into_iter()
                .chain(profile_addresses.iter().map(String::as_str))
                .collect();
            for value in primary
                .iter()
                .copied()
                .chain(mail.to.iter().map(String::as_str))
            {
                if !is_own(value, &own) {
                    push_address(&mut to, value, None, &[]);
                }
            }
            for value in &mail.cc {
                if !is_own(value, &own) {
                    push_address(&mut cc, value, None, &to);
                }
            }
        }
        ComposeKind::Forward => {}
    }
    ComposeRequest {
        mode,
        account_id: mail.account_id.clone(),
        to,
        cc,
        source: SourceMessage {
            email_id: mail.id.clone(),
            from: sender_label(mail),
            subject: mail.subject.clone(),
            sent_at: Some(mail.sent_at.clone()),
            body_text: if opened.detail.body.text.trim().is_empty() {
                opened
                    .html
                    .as_ref()
                    .map_or_else(String::new, |body| body.main.clone())
            } else {
                opened.detail.body.text.clone()
            },
        },
    }
}

fn normalized_address(raw: &str) -> Option<&str> {
    let address = raw
        .rsplit_once('<')
        .and_then(|(_, tail)| tail.trim().strip_suffix('>'))
        .unwrap_or(raw)
        .trim();
    (address.contains('@') && !address.contains(['\r', '\n', ',', ';'])).then_some(address)
}

fn is_own(raw: &str, own: &[&str]) -> bool {
    normalized_address(raw)
        .is_some_and(|address| own.iter().any(|own| own.eq_ignore_ascii_case(address)))
}

fn push_address(target: &mut Vec<String>, raw: &str, own: Option<&str>, other: &[String]) {
    let Some(address) = normalized_address(raw) else {
        return;
    };
    if own.is_some_and(|own| own.eq_ignore_ascii_case(address))
        || target
            .iter()
            .chain(other)
            .any(|item| item.eq_ignore_ascii_case(address))
    {
        return;
    }
    target.push(address.to_owned());
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum SaveError {
    #[error("请输入包含文件名的绝对路径。")]
    InvalidPath,
    #[error("附件下载失败：{0}")]
    Download(NetError),
    #[error("无法保存附件：{0}")]
    File(String),
}

fn reader_path(id: &str, local_eml: bool) -> String {
    let path = message_path(id);
    if local_eml {
        format!("{path}/local")
    } else {
        path
    }
}

async fn download_attachment(
    client: ApiClient,
    endpoint: String,
    path: PathBuf,
) -> Result<(), SaveError> {
    let bytes = client
        .get_bytes(&endpoint)
        .await
        .map_err(SaveError::Download)?;
    save_bytes(&path, &bytes).await
}

pub(super) async fn save_bytes(path: &Path, bytes: &[u8]) -> Result<(), SaveError> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|error| SaveError::File(error.to_string()))?;
    let result = async {
        file.write_all(bytes).await?;
        file.flush().await
    }
    .await;
    if let Err(error) = result {
        return Err(SaveError::File(format!("{error}，目标可能含有部分数据。")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;

    use super::*;
    use crate::net::{ApiToken, NetConfig};

    fn message_detail() -> MessageDetailResponse {
        serde_json::from_value(serde_json::json!({
            "message": {
                "id": "id", "accountId": "acct", "uid": "u", "messageId": "m",
                "threadId": null, "fromName": "Sender", "fromEmail": "s@example.invalid",
                "to": ["Me <Me@example.invalid>", "P <p@example.invalid>"],
                "cc": ["ME@example.invalid", "p@example.invalid", "s@example.invalid", "c@example.invalid"],
                "subject": "Question", "sentAt": "2026-11-12T00:00:00Z", "bodyText": "hello",
                "hasAttachments": false, "headers": {}, "createdAt": "2026-11-12T00:00:00Z"
            },
            "body": {"text": "hello", "html": "<p>HTML</p><blockquote>history</blockquote>"},
            "attachments": [], "folder": "INBOX", "isRead": true, "categoryIds": []
        })).expect("valid frozen message fixture")
    }

    #[test]
    fn loading_to_body_recreates_the_scrollable_widget_state() {
        let mut reader = Reader {
            detail: DetailState::Loading,
            ..Reader::default()
        };
        let mut tree = {
            let loading: Element<'_, Message> =
                iced::widget::column![reader.view(true, false, None, false, false)].into();
            loading.as_widget().children().pop().expect("reader tree")
        };
        let _ = reader.update(
            Message::Loaded(reader.revision, Ok(Box::new(message_detail()))),
            None,
            None,
            &[],
        );
        let loaded = reader.view(true, false, None, false, false);
        tree.diff(loaded.as_widget());
        let fresh = loaded.as_widget().children();
        let mut pending = tree.children.iter().zip(fresh).collect::<Vec<_>>();
        while let Some((cached, rebuilt)) = pending.pop() {
            assert_eq!(cached.tag, rebuilt.tag);
            assert_eq!(cached.children.len(), rebuilt.children.len());
            pending.extend(cached.children.iter().zip(rebuilt.children));
        }
    }

    #[test]
    fn reply_all_keeps_recipient_roles_and_excludes_self_and_duplicates() {
        let opened = OpenMessage::new(Box::new(message_detail()));
        let request = compose_request(
            &opened,
            ComposeKind::ReplyAll,
            Some("me@example.invalid"),
            &[],
        );
        assert_eq!(request.to, ["s@example.invalid", "p@example.invalid"]);
        assert_eq!(request.cc, ["c@example.invalid"]);
        assert_eq!(request.source.email_id, "id");
        assert_eq!(opened.body(BodyMode::Html).main, "HTML");
        assert_eq!(opened.body(BodyMode::Html).quoted, "history");
        assert_eq!(opened.body(BodyMode::Plain).main, "hello");
        let forward = compose_request(
            &opened,
            ComposeKind::Forward,
            Some("me@example.invalid"),
            &[],
        );
        assert!(forward.to.is_empty() && forward.cc.is_empty());
    }

    #[test]
    fn reply_all_uses_reply_to_and_excludes_profile_aliases() {
        let mut detail = message_detail();
        detail.reply_to = vec!["meeting@example.invalid".to_owned()];
        let opened = OpenMessage::new(Box::new(detail));
        let request = compose_request(
            &opened,
            ComposeKind::ReplyAll,
            Some("me@example.invalid"),
            &[
                "C@EXAMPLE.INVALID".to_owned(),
                "s@example.invalid".to_owned(),
            ],
        );
        assert_eq!(request.to, ["meeting@example.invalid", "p@example.invalid"]);
        assert!(request.cc.is_empty());
        let request = compose_request(&opened, ComposeKind::Reply, None, &[]);
        assert_eq!(request.to, ["s@example.invalid"]);
    }

    #[tokio::test]
    async fn attachment_uses_authenticated_raw_bytes_and_keeps_existing_file() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback listener");
        let base = format!("http://{}", listener.local_addr().expect("local address"));
        let token = ApiToken::parse("synthetic-attachment-test");
        let client =
            ApiClient::new(NetConfig::new(&base, token).expect("local config")).expect("client");
        let fixture = b"\0\xff<html>inert</html>";
        let endpoint = format!(
            "{}/attachments/{}",
            message_path("id/one"),
            path_segment("file#2")
        );
        let path = std::env::temp_dir().join(format!("mc-reader-{}", uuid::Uuid::new_v4()));
        let server = async {
            let (mut stream, _) = listener.accept().await.expect("client connection");
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let size = stream.read(&mut buffer).await.expect("request bytes");
                assert!(
                    size > 0 && request.len() < 4096,
                    "request header incomplete"
                );
                request.extend_from_slice(&buffer[..size]);
            }
            let request = String::from_utf8(request).expect("HTTP header text");
            assert!(
                request.starts_with("GET /api/messages/id%2Fone/attachments/file%232 HTTP/1.1\r\n")
            );
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("\r\nauthorization: bearer synthetic-attachment-test\r\n")
            );
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                fixture.len()
            );
            stream
                .write_all(head.as_bytes())
                .await
                .expect("response headers");
            stream.write_all(fixture).await.expect("binary body");
        };
        let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(server, download_attachment(client, endpoint, path.clone()))
        })
        .await
        .expect("bounded loopback transfer");
        result.expect("save attachment");
        assert!(matches!(
            save_bytes(&path, b"overwrite").await,
            Err(SaveError::File(_))
        ));
        assert_eq!(tokio::fs::read(&path).await.expect("saved file"), fixture);
        tokio::fs::remove_file(&path)
            .await
            .expect("remove synthetic output");
    }
}
