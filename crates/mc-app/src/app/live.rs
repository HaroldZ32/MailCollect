use iced::{Element, Subscription, Task};
use mc_shared::events::ServerEvent;

use super::{Message as ShellMessage, Page};
use crate::components::toast::ToastQueue;
use crate::net::{self, ApiClient, ConnectionState, NetError, NetEvent};
use crate::pages::{
    addressbook, calendar, composer, extensions, keymanager, mail, onboarding, print, reader,
    rules, search, settings, tasks, timeline,
};
use crate::theme::Severity;

#[derive(Debug, Clone)]
pub enum Message {
    Onboarding(onboarding::Message),
    Settings(settings::Message),
    AddressBook(addressbook::Message),
    Extensions(extensions::Message),
    Calendar(Box<calendar::Message>),
    KeyManager(Box<keymanager::Message>),
    Composer(u64, composer::Message),
    Mailbox(Box<mail::Message>),
    Search(search::Message),
    Rules(rules::Message),
    Print(print::Message),
    Tasks(tasks::Message),
    Timeline(timeline::Message),
    NotificationPrefs(u64, Result<mc_shared::api::SettingsResponse, NetError>),
    NotificationFlush(crate::notifications::Flush),
    NotificationClicked(Option<crate::notifications::Target>),
}

enum Link {
    Offline,
    HandshakeFailed(NetError),
    Stream(ConnectionState),
}

pub(super) struct Live {
    client: Option<ApiClient>,
    stream_epoch: u64,
    session: u64,
    link: Link,
    check_first_run: bool,
    first_run_reading: bool,
    onboarding: onboarding::Onboarding,
    settings: settings::SettingsPage,
    addressbook: addressbook::AddressBook,
    extensions: extensions::ExtensionsPage,
    calendar: calendar::Calendar,
    calendar_reminders: std::collections::HashSet<String>,
    keymanager: keymanager::KeyManager,
    composer: composer::ComposerPage,
    composer_epoch: u64,
    mailbox: mail::Mailbox,
    mailbox_loaded: bool,
    notifications: crate::notifications::Queue,
    notification_prefs: Option<(bool, bool)>,
    notification_prefs_revision: u64,
    search: search::SearchPage,
    rules: rules::RulesPage,
    print: print::PrintPage,
    tasks: tasks::TasksPage,
    timeline: timeline::TimelinePage,
}

impl Live {
    pub(super) fn new(offline: bool, check_first_run: bool) -> Self {
        let (client, link) = if offline {
            (None, Link::Offline)
        } else {
            Self::handshake(net::connect())
        };
        Self::with_client(client, link, check_first_run)
    }

    fn handshake(result: Result<ApiClient, NetError>) -> (Option<ApiClient>, Link) {
        match result {
            Ok(client) if client.has_token() => {
                (Some(client), Link::Stream(ConnectionState::Connecting))
            }
            Ok(_) => (None, Link::HandshakeFailed(NetError::MissingToken)),
            Err(error) => (None, Link::HandshakeFailed(error)),
        }
    }

    fn with_client(client: Option<ApiClient>, link: Link, check_first_run: bool) -> Self {
        let mut mailbox = mail::Mailbox::new(client.clone());
        mailbox.set_online(false);
        Self {
            onboarding: onboarding::Onboarding::new(client.clone()),
            settings: settings::SettingsPage::new(client.clone()),
            addressbook: addressbook::AddressBook::new(client.clone()),
            extensions: extensions::ExtensionsPage::new(client.clone()),
            calendar: calendar::Calendar::new(client.clone()),
            calendar_reminders: std::collections::HashSet::new(),
            keymanager: keymanager::KeyManager::new(client.clone()),
            composer: composer::ComposerPage::new(client.clone()),
            composer_epoch: 0,
            mailbox,
            mailbox_loaded: false,
            notifications: crate::notifications::Queue::default(),
            notification_prefs: None,
            notification_prefs_revision: 0,
            search: search::SearchPage::new(client.clone()),
            rules: rules::RulesPage::new(client.clone()),
            print: print::PrintPage::new(client.clone()),
            tasks: tasks::TasksPage::new(client.clone()),
            timeline: timeline::TimelinePage::new(client.clone()),
            client,
            stream_epoch: 0,
            session: 0,
            link,
            check_first_run,
            first_run_reading: false,
        }
    }

    pub(super) fn retry(&mut self) {
        let (client, link) = Self::handshake(net::connect());
        let stream_epoch = self.stream_epoch.wrapping_add(1);
        match (&self.client, &client) {
            (Some(old), Some(new)) if old.same_config(new) => self.link = link,
            _ => {
                let session = self.session.wrapping_add(1);
                *self = Self::with_client(client, link, self.check_first_run);
                self.session = session;
            }
        }
        self.stream_epoch = stream_epoch;
        self.mailbox.set_online(false);
    }

    pub(super) fn is_current_connection(&self, epoch: u64) -> bool {
        self.stream_epoch == epoch
    }

    pub(super) fn is_current_session(&self, session: u64) -> bool {
        self.session == session
    }

    pub(super) fn can_request(&self) -> bool {
        self.client.is_some()
    }

    pub(super) fn online(&self) -> bool {
        matches!(self.link, Link::Stream(ConnectionState::Connected))
    }

    pub(super) fn status(&self) -> &'static str {
        match &self.link {
            Link::Offline => "离线模式",
            Link::HandshakeFailed(_) => "无法连接本地服务",
            Link::Stream(state) => state.label(),
        }
    }

    pub(super) fn detail(&self) -> Option<String> {
        match &self.link {
            Link::Offline => None,
            Link::HandshakeFailed(NetError::MissingToken) => {
                Some("请用与 mc-server 相同的 MAILCOLLECT_TOKEN 启动桌面应用。".to_owned())
            }
            Link::HandshakeFailed(error) => Some(format!(
                "{}。请确认 mc-server 已启动，且 MC_API_URL 或 MC_ADDR_FILE 指向本地服务。",
                net::redact(error.user_message()),
            )),
            Link::Stream(ConnectionState::Unauthorized { .. }) => Some(
                "请确认 mc-app 与 mc-server 使用相同的 MAILCOLLECT_TOKEN，然后重启桌面应用。"
                    .to_owned(),
            ),
            Link::Stream(ConnectionState::Unavailable { message }) => {
                Some(format!("{}。仍可手动刷新当前页。", net::redact(message),))
            }
            Link::Stream(state) => state.detail(),
        }
    }

    pub(super) fn can_retry(&self) -> bool {
        !matches!(self.link, Link::Stream(ConnectionState::Connecting))
    }

    pub(super) fn subscription(&self) -> Subscription<ShellMessage> {
        if matches!(&self.link, Link::Stream(state) if state.is_terminal()) {
            return Subscription::none();
        }
        match self.client.clone() {
            Some(client) => net::event_subscription(client)
                .with(self.stream_epoch)
                .map(|(epoch, event)| ShellMessage::Network(epoch, event)),
            None => Subscription::none(),
        }
    }

    fn wrap(epoch: u64, message: Message) -> ShellMessage {
        ShellMessage::Live(epoch, Box::new(message))
    }

    pub(super) fn start(&mut self, page: Page) -> Task<ShellMessage> {
        Task::batch([
            self.start_page(page),
            self.load_notification_preferences(),
            self.refresh_themes(),
        ])
    }

    pub(super) fn resolved_theme(&self) -> crate::themes::render::Resolved {
        self.settings.resolved_theme()
    }

    fn refresh_themes(&mut self) -> Task<ShellMessage> {
        let session = self.session;
        self.settings
            .refresh_themes()
            .map(move |message| Self::wrap(session, Message::Settings(message)))
    }

    fn start_page(&mut self, page: Page) -> Task<ShellMessage> {
        if self.check_first_run && self.can_request() {
            if self.first_run_reading {
                return Task::none();
            }
            self.first_run_reading = true;
            self.load(Page::Onboarding)
        } else {
            self.load(page)
        }
    }

    pub(super) fn mount(&mut self, page: Page, changed: bool) -> Task<ShellMessage> {
        if page != Page::KeyManager {
            self.keymanager.clear_secret();
        }
        let session = self.session;
        let remote = self
            .mailbox
            .remote_view(page == Page::Reader)
            .map(move |message| Self::wrap(session, Self::mailbox_message(message)));
        let mount = self.mount_page(page, changed);
        Task::batch([remote, mount])
    }

    fn mount_page(&mut self, page: Page, changed: bool) -> Task<ShellMessage> {
        let epoch = self.session;
        match page {
            Page::Search => {
                return self
                    .search
                    .mount()
                    .map(move |message| Self::wrap(epoch, Message::Search(message)));
            }
            Page::Inbox => {
                if changed {
                    self.mailbox.reset_scroll();
                }
                if self.mailbox_loaded {
                    let session = self.session;
                    return self
                        .mailbox
                        .refresh_badges()
                        .map(move |event| Self::wrap(session, Self::mailbox_message(event)));
                }
            }
            Page::Onboarding if !self.onboarding.is_loading() => return Task::none(),
            Page::Reader => return Task::none(),
            _ => {}
        }
        self.load(page)
    }

    pub(super) fn load(&mut self, page: Page) -> Task<ShellMessage> {
        let epoch = self.session;
        match page {
            Page::Onboarding => self.onboarding.load().map(Message::Onboarding),
            Page::Settings => self.settings.load().map(Message::Settings),
            Page::Calendar => self
                .calendar
                .mount()
                .map(|event| Message::Calendar(Box::new(event))),
            Page::Composer => {
                let composer_epoch = self.composer_epoch;
                Task::batch([self.composer.load(), self.composer.extension_hooks()])
                    .map(move |message| Message::Composer(composer_epoch, message))
            }
            Page::Search => self.search.load().map(Message::Search),
            Page::Inbox => {
                self.mailbox_loaded = self.can_request();
                self.mailbox.load().map(Self::mailbox_message)
            }
            Page::Reader => self
                .mailbox
                .update(mail::Message::Reader(reader::Message::Retry))
                .map(Self::mailbox_message),
            Page::Rules => self.rules.load().map(Message::Rules),
            Page::Print => self
                .print
                .update(print::Message::Reload)
                .map(Message::Print),
            Page::Addressbook => self.addressbook.load().map(Message::AddressBook),
            Page::Extensions => self.extensions.load().map(Message::Extensions),
            Page::KeyManager => self
                .keymanager
                .load()
                .map(|message| Message::KeyManager(Box::new(message))),
            Page::Tasks => self.tasks.load().map(Message::Tasks),
            Page::Timeline => self.timeline.load().map(Message::Timeline),
        }
        .map(move |message| Self::wrap(epoch, message))
    }

    pub(super) fn view(&self, page: Page) -> Option<Element<'_, ShellMessage>> {
        let epoch = self.session;
        let element = match page {
            Page::Onboarding => self.onboarding.view().map(Message::Onboarding),
            Page::Settings => self.settings.view().map(Message::Settings),
            Page::Calendar => self
                .calendar
                .view()
                .map(|event| Message::Calendar(Box::new(event))),
            Page::Composer => {
                let composer_epoch = self.composer_epoch;
                self.composer
                    .view()
                    .map(move |message| Message::Composer(composer_epoch, message))
            }
            Page::Inbox => self.mailbox.view().map(Self::mailbox_message),
            Page::Search => self.search.view().map(Message::Search),
            Page::Reader => self.mailbox.reader_view().map(Self::mailbox_message),
            Page::Rules => self.rules.view().map(Message::Rules),
            Page::Print => self.print.view().map(Message::Print),
            Page::Addressbook => self.addressbook.view().map(Message::AddressBook),
            Page::Extensions => self.extensions.view().map(Message::Extensions),
            Page::KeyManager => self
                .keymanager
                .view()
                .map(|message| Message::KeyManager(Box::new(message))),
            Page::Tasks => self.tasks.view().map(Message::Tasks),
            Page::Timeline => self.timeline.view().map(Message::Timeline),
        };
        Some(element.map(move |message| Self::wrap(epoch, message)))
    }

    pub(super) fn update(
        &mut self,
        page: Page,
        message: Message,
        toasts: &mut ToastQueue,
    ) -> (Task<ShellMessage>, Option<Page>) {
        let epoch_for_print = self.session;
        let mut destination = None;
        let task = match message {
            Message::Extensions(message) => {
                self.extensions.update(message).map(Message::Extensions)
            }
            Message::NotificationPrefs(revision, result) => {
                if revision == self.notification_prefs_revision
                    && let Ok(response) = result
                {
                    self.set_notification_preferences(&response.settings);
                }
                return (Task::none(), None);
            }
            Message::NotificationFlush(flush) => return (self.flush_notification(&flush), None),
            Message::NotificationClicked(target) => {
                return target.map_or_else(
                    || (Task::none(), None),
                    |target| self.notification_clicked(target, toasts),
                );
            }
            Message::Onboarding(message) => {
                let mut load_current_page = false;
                if self.check_first_run {
                    match &message {
                        onboarding::Message::Loaded(Ok(init)) => {
                            self.first_run_reading = false;
                            self.check_first_run = false;
                            if onboarding::Onboarding::auto_open(init) && page != Page::Onboarding {
                                destination = Some(Page::Onboarding);
                            } else {
                                load_current_page = page != Page::Onboarding;
                            }
                        }
                        onboarding::Message::Loaded(Err(error)) => {
                            self.first_run_reading = false;
                            if page != Page::Onboarding {
                                toasts.push(
                                    Severity::Warning,
                                    "无法读取初始化状态",
                                    Some(net::redact(error)),
                                );
                                load_current_page = true;
                            }
                        }
                        _ => {}
                    }
                }
                let task = self.onboarding.update(message);
                if load_current_page {
                    return (self.load(page), None);
                }
                if let Some(event) = self.onboarding.next_event() {
                    destination = Some(match event {
                        onboarding::WizardEvent::Completed | onboarding::WizardEvent::Skipped => {
                            Page::Inbox
                        }
                        onboarding::WizardEvent::OpenSettings => Page::Settings,
                    });
                }
                task.map(Message::Onboarding)
            }
            Message::Settings(message) => {
                if let settings::Message::SettingsLoaded(Ok(response))
                | settings::Message::GeneralSaved(Ok(response)) = &message
                {
                    self.set_notification_preferences(&response.settings);
                }
                let task = self.settings.update(message);
                if let Some(settings::SettingsEvent::OpenOnboarding) = self.settings.next_event() {
                    self.onboarding.reopen();
                    destination = Some(Page::Onboarding);
                }
                task.map(Message::Settings)
            }
            Message::Composer(composer_epoch, message) => {
                if composer_epoch != self.composer_epoch {
                    return (Task::none(), None);
                }
                let task = self.composer.update(message);
                if let Some(composer::ComposerEvent::Sent { .. }) = self.composer.next_event() {
                    toasts.push(Severity::Success, "邮件已发送", None);
                }
                task.map(move |message| Message::Composer(composer_epoch, message))
            }
            Message::Mailbox(message) => {
                let task = self.mailbox.update(*message);
                if let Some((id, subject)) = self.mailbox.next_print() {
                    destination = Some(Page::Print);
                    let print = self
                        .print
                        .open(
                            mc_shared::print::PrintDocument::Message { message_id: id },
                            subject,
                            Page::Reader,
                        )
                        .map(Message::Print);
                    return (
                        Task::batch([task.map(Self::mailbox_message), print])
                            .map(move |message| Self::wrap(epoch_for_print, message)),
                        destination,
                    );
                }
                destination = self.mailbox_destination(toasts);
                task.map(Self::mailbox_message)
            }
            Message::Search(search::Message::Open(id, local)) => {
                let task = self.mailbox.open(id, local);
                destination = self.mailbox_destination(toasts);
                task.map(Self::mailbox_message)
            }
            Message::Search(message) => self.search.update(message).map(Message::Search),
            Message::Rules(message) => self.rules.update(message).map(Message::Rules),
            Message::Calendar(message) if matches!(*message, calendar::Message::Print) => {
                if let Some(doc) = self.calendar.print_document() {
                    destination = Some(Page::Print);
                    self.print
                        .open(doc, "日历日程".into(), Page::Calendar)
                        .map(Message::Print)
                } else {
                    Task::none()
                }
            }
            Message::Calendar(message) => self
                .calendar
                .update(*message)
                .map(|event| Message::Calendar(Box::new(event))),
            Message::KeyManager(message) => self
                .keymanager
                .update(*message)
                .map(|message| Message::KeyManager(Box::new(message))),
            Message::Print(print::Message::Back) => {
                destination = Some(self.print.back());
                Task::none()
            }
            Message::Print(message) => self.print.update(message).map(Message::Print),
            Message::AddressBook(message) => {
                self.addressbook.update(message).map(Message::AddressBook)
            }
            Message::Tasks(message) => {
                let task = self.tasks.update(message);
                destination = self.tasks.next_event().map(|event| match event {
                    tasks::TasksEvent::OpenTimeline => Page::Timeline,
                    tasks::TasksEvent::OpenMailbox => Page::Inbox,
                });
                task.map(Message::Tasks)
            }
            Message::Timeline(message) => {
                let task = self.timeline.update(message);
                destination = self.timeline.next_event().map(|event| match event {
                    timeline::TimelineEvent::OpenTasks => Page::Tasks,
                    timeline::TimelineEvent::OpenMailbox => Page::Inbox,
                });
                task.map(Message::Timeline)
            }
        };
        let epoch = self.session;
        (
            task.map(move |message| Self::wrap(epoch, message)),
            destination,
        )
    }
}

mod server;

mod mailbox;
mod notifications;
