use super::*;

impl Live {
    pub(in crate::app) fn network(
        &mut self,
        page: Page,
        event: NetEvent,
        toasts: &mut ToastQueue,
    ) -> Task<ShellMessage> {
        match event {
            NetEvent::State(state) => {
                let was_online = self.online();
                self.mailbox.set_online(state.is_online());
                self.link = Link::Stream(state);
                if !was_online && self.online() {
                    let start = if page == Page::Reader {
                        let session = self.session;
                        self.mailbox
                            .remote_view(true)
                            .map(move |message| Self::wrap(session, Self::mailbox_message(message)))
                    } else {
                        self.start(page)
                    };
                    let badges =
                        if self.mailbox_loaded && !matches!(page, Page::Inbox | Page::Search) {
                            let session = self.session;
                            self.mailbox.refresh_badges().map(move |message| {
                                Self::wrap(session, Self::mailbox_message(message))
                            })
                        } else {
                            Task::none()
                        };
                    Task::batch([start, badges, self.refresh_themes()])
                } else {
                    Task::none()
                }
            }
            NetEvent::Server(event) => {
                let notification = match &event {
                    ServerEvent::Email(data) if self.online() => {
                        self.queue_notification(data.clone())
                    }
                    ServerEvent::AccountSync(data) => {
                        self.notifications.cancel_account(&data.account_id);
                        Task::none()
                    }
                    _ => Task::none(),
                };
                Task::batch([
                    self.forward_mail_event(&event),
                    self.server_event(page, event, toasts),
                    notification,
                ])
            }
            NetEvent::Malformed { event, detail } => {
                tracing::warn!(%event, detail = %net::redact(&detail), "invalid desktop SSE frame");
                toasts.push(Severity::Warning, "无法读取一条服务事件", None);
                Task::none()
            }
        }
    }

    fn server_event(
        &mut self,
        page: Page,
        event: ServerEvent,
        toasts: &mut ToastQueue,
    ) -> Task<ShellMessage> {
        match event {
            ServerEvent::Task(_) if matches!(page, Page::Tasks | Page::Timeline) => self.load(page),
            ServerEvent::Send(event) => {
                self.composer.apply_send_event(&event);
                Task::none()
            }
            ServerEvent::Error(event) => {
                toasts.push(
                    Severity::Danger,
                    "后台操作失败",
                    Some(net::redact(&event.message)),
                );
                Task::none()
            }
            ServerEvent::Recompute(progress) => {
                if progress.finished {
                    toasts.push(Severity::Success, "规则重算完成", None);
                }
                Task::none()
            }
            ServerEvent::DeviceCode(event) => {
                toasts.push(
                    Severity::Info,
                    net::redact(&event.message),
                    Some(format!("{} · {}", event.verification_uri, event.user_code)),
                );
                Task::none()
            }
            ServerEvent::DeviceLogin(event) => {
                let (severity, title) = if event.ok {
                    (Severity::Success, "邮箱登录成功")
                } else {
                    (Severity::Danger, "邮箱登录失败")
                };
                toasts.push(severity, title, Some(net::redact(&event.detail)));
                if page == Page::Settings {
                    self.load(Page::Settings)
                } else {
                    Task::none()
                }
            }
            ServerEvent::ExtensionsChanged { .. } => self.refresh_extensions(page),
            ServerEvent::ThemesChanged { .. } => self.refresh_themes(),
            ServerEvent::Resync(_) if page == Page::Inbox && !self.check_first_run => {
                Task::batch([self.refresh_extensions(page), self.refresh_themes()])
            }
            ServerEvent::Resync(_) => self.start(page),
            ServerEvent::CalendarChanged { .. } if page == Page::Calendar => self.load(page),
            ServerEvent::CalendarReminder { reminder_id, .. } => {
                if !self.calendar_reminders.insert(reminder_id) {
                    return Task::none();
                }
                toasts.push(Severity::Info, "日历提醒", None);
                Task::perform(
                    async {
                        let result = tokio::task::spawn_blocking(|| {
                            notify_rust::Notification::new()
                                .summary("MailCollect · 日历提醒")
                                .show()
                        })
                        .await;
                        if !matches!(result, Ok(Ok(_))) {
                            tracing::debug!("native calendar notification unavailable");
                        }
                    },
                    |()| ShellMessage::Tick(std::time::Instant::now()),
                )
            }
            ServerEvent::CalendarChanged { .. }
            | ServerEvent::InviteChanged { .. }
            | ServerEvent::RemoteContentChanged { .. }
            | ServerEvent::Ready(_)
            | ServerEvent::Sync(_)
            | ServerEvent::AccountSync(_)
            | ServerEvent::Email(_)
            | ServerEvent::Extract(_)
            | ServerEvent::Task(_)
            | ServerEvent::Classification(_) => Task::none(),
        }
    }
    fn refresh_extensions(&mut self, page: Page) -> Task<ShellMessage> {
        let epoch = self.session;
        let composer_epoch = self.composer_epoch;
        let composer = self
            .composer
            .extension_hooks()
            .map(move |message| Message::Composer(composer_epoch, message));
        let mailbox = self.mailbox.extension_hooks().map(Self::mailbox_message);
        let manager = if page == Page::Extensions {
            self.extensions.load().map(Message::Extensions)
        } else {
            Task::none()
        };
        Task::batch([composer, mailbox, manager]).map(move |message| Self::wrap(epoch, message))
    }
}
