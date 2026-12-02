//! Root iced application shell and navigation.
//!
//! Network and page effects pass through `live`; the shell owns navigation,
//! the split pane, connection status, and toasts.

mod live;

use crate::themes::render::text;
use std::time::{Duration, Instant};

use crate::components::split_pane::SplitPane;
use crate::components::toast::{self, ToastQueue};
use crate::fonts;
use crate::theme::{self, Severity};
use iced::widget::{button, column, container, pane_grid, row, space, stack};
use iced::{Element, Length, Subscription, Task, Theme};
use live::Live;

/// Every top-level page of the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    /// Mailbox: folders and the virtualized message list.
    Inbox,
    /// Extracted tasks.
    Tasks,
    /// Timeline / Gantt.
    Timeline,
    /// Rules and categories.
    Rules,
    /// Settings.
    Settings,
    /// First-run wizard.
    Onboarding,
    /// Message reader.
    Reader,
    /// Composer.
    Composer,
    /// Local search.
    Search,
    /// Address book.
    Addressbook,
    /// Calendar.
    Calendar,
    /// Key manager.
    KeyManager,
    /// Extensions.
    Extensions,
    /// Print / PDF export.
    Print,
}

impl Page {
    /// Every page, in navigation order.
    pub const ALL: [Page; 14] = [
        Page::Inbox,
        Page::Tasks,
        Page::Timeline,
        Page::Rules,
        Page::Settings,
        Page::Onboarding,
        Page::Reader,
        Page::Composer,
        Page::Search,
        Page::Addressbook,
        Page::Calendar,
        Page::KeyManager,
        Page::Extensions,
        Page::Print,
    ];

    /// The pages in the primary navigation.
    pub const NAV: [Page; 7] = [
        Page::Inbox,
        Page::Composer,
        Page::Tasks,
        Page::Timeline,
        Page::Rules,
        Page::Settings,
        Page::Onboarding,
    ];

    /// The secondary pages behind the "更多视图" group.
    pub const MORE: [Page; 7] = [
        Page::Search,
        Page::Addressbook,
        Page::Calendar,
        Page::Reader,
        Page::KeyManager,
        Page::Extensions,
        Page::Print,
    ];

    /// The stable id used by `MC_APP_PAGE` and by evidence file names.
    pub fn id(self) -> &'static str {
        match self {
            Page::Inbox => "inbox",
            Page::Tasks => "tasks",
            Page::Timeline => "timeline",
            Page::Rules => "rules",
            Page::Settings => "settings",
            Page::Onboarding => "onboarding",
            Page::Reader => "reader",
            Page::Composer => "composer",
            Page::Search => "search",
            Page::Addressbook => "addressbook",
            Page::Calendar => "calendar",
            Page::KeyManager => "keymanager",
            Page::Extensions => "extensions",
            Page::Print => "print",
        }
    }

    /// Parses a [`Page::id`].
    pub fn from_id(value: &str) -> Option<Page> {
        Page::ALL
            .iter()
            .copied()
            .find(|page| page.id().eq_ignore_ascii_case(value.trim()))
    }

    /// The Chinese page title (AC-M1-20: labels are CJK).
    pub fn title(self) -> &'static str {
        match self {
            Page::Inbox => "收件箱",
            Page::Tasks => "待办",
            Page::Timeline => "时间线",
            Page::Rules => "规则",
            Page::Settings => "设置",
            Page::Onboarding => "初始化",
            Page::Reader => "阅读",
            Page::Composer => "撰写",
            Page::Search => "搜索",
            Page::Addressbook => "地址簿",
            Page::Calendar => "日历",
            Page::KeyManager => "密钥",
            Page::Extensions => "扩展",
            Page::Print => "打印",
        }
    }

    /// The one-line subtitle under the page title, ported from the reference
    /// shell's page metadata.
    pub fn subtitle(self) -> &'static str {
        match self {
            Page::Inbox => "引文与签名已剥离 · 群发单独标记 · 点开看正文",
            Page::Tasks => "点名给我的才自动入库，群发与不确定的等你确认",
            Page::Timeline => "拖拽改期、拖手柄改时长，到期任务是一个可拖动的到期点",
            Page::Rules => "条件树（与 / 或 / 非、括号）决定每封邮件进入哪个分类",
            Page::Settings => "档案、邮箱账号与 LLM 供应商",
            Page::Onboarding => "三步向导：用户档案 · 邮箱账号 · LLM 供应商",
            Page::Reader => "HTML 与纯文本切换，远程内容默认阻断",
            Page::Composer => "收件人、附件与每账号签名，停输 3 秒自动存草稿",
            Page::Search => "本地全文搜索 · 可选邮箱服务器搜索",
            Page::Addressbook => "本地联系人；收件人自动补全不依赖外部服务",
            Page::Calendar => "本地日历、ICS 导入导出与会议邀请",
            Page::KeyManager => "OpenPGP 与 S/MIME 密钥都在本地保管",
            Page::Extensions => "WASM 扩展，先过沙箱威胁模型",
            Page::Print => "打印与 PDF 导出",
        }
    }

    /// The single-character glyph shown in the collapsed rail.
    ///
    /// CJK glyphs are used instead of an icon font so the rail cannot show
    /// tofu with only the bundled CJK family installed (AC-M1-20).
    pub fn glyph(self) -> &'static str {
        match self {
            Page::Inbox => "邮",
            Page::Tasks => "待",
            Page::Timeline => "线",
            Page::Rules => "规",
            Page::Settings => "设",
            Page::Onboarding => "启",
            Page::Reader => "读",
            Page::Composer => "写",
            Page::Search => "搜",
            Page::Addressbook => "址",
            Page::Calendar => "历",
            Page::KeyManager => "钥",
            Page::Extensions => "扩",
            Page::Print => "打",
        }
    }
}

/// Which pane a grid cell shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneId {
    /// The current page.
    Main,
    /// The detail / inspector pane.
    Inspector,
}

#[derive(Debug, Clone)]
pub enum Message {
    Navigate(Page),
    Refresh,
    RetryConnection,
    Live(u64, Box<live::Message>),
    Network(u64, crate::net::NetEvent),
    ToggleNavigation,
    PaneSplit,
    PaneResized(pane_grid::ResizeEvent),
    PaneMaximized(pane_grid::Pane),
    PaneRestored,
    PaneClosed(pane_grid::Pane),
    ToastDismissed(u64),
    ToastCleared,
    MailKey(crate::keymap::Command),
    MailKeyChecked(Page, crate::keymap::Command, bool),
    ShortcutHelp,
    Tick(Instant),
    Exit,
}

pub struct McApp {
    page: Page,
    panes: SplitPane<PaneId>,
    nav_collapsed: bool,
    toasts: ToastQueue,
    live: Live,
    shortcut_help: bool,
}

impl McApp {
    fn new(page: Page, live: Live) -> Self {
        Self {
            page,
            panes: SplitPane::single(PaneId::Main),
            nav_collapsed: false,
            toasts: ToastQueue::new(),
            live,
            shortcut_help: false,
        }
    }

    pub fn boot() -> (Self, Task<Message>) {
        let page = std::env::var("MC_APP_PAGE")
            .ok()
            .and_then(|value| Page::from_id(&value));
        let live = Live::new(env_flag("MC_APP_OFFLINE"), page.is_none());
        let mut app = Self::new(page.unwrap_or(Page::Inbox), live);
        let exit = std::env::var("MC_APP_EXIT_AFTER_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(|millis| {
                Task::perform(
                    async move { tokio::time::sleep(Duration::from_millis(millis)).await },
                    |()| Message::Exit,
                )
            })
            .unwrap_or_else(Task::none);
        let load = app.live.start(app.page);
        (app, Task::batch([load, exit]))
    }

    pub fn title(&self) -> String {
        format!("MailCollect — {}", self.page.title())
    }

    pub fn theme(&self) -> Theme {
        theme::select_for_render(self.live.resolved_theme());
        theme::app_theme()
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let heartbeat = if self.toasts.is_empty() {
            Subscription::none()
        } else {
            iced::time::every(Duration::from_secs(1)).map(Message::Tick)
        };
        let keys = if matches!(self.page, Page::Inbox | Page::Reader) {
            crate::keymap::subscription().map(Message::MailKey)
        } else {
            Subscription::none()
        };
        Subscription::batch([self.live.subscription(), heartbeat, keys])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Navigate(page) => return self.navigate(page),
            Message::Refresh => return self.live.load(self.page),
            Message::RetryConnection => {
                self.live.retry();
                return self.live.start(self.page);
            }
            Message::Network(epoch, event) => {
                if self.live.is_current_connection(epoch) {
                    return self.live.network(self.page, event, &mut self.toasts);
                }
            }
            Message::Live(session, message) => {
                if !self.live.is_current_session(session) {
                    return Task::none();
                }
                let (task, action) = self.live.update(self.page, *message, &mut self.toasts);
                let navigate = action.map_or_else(Task::none, |page| self.navigate(page));
                return Task::batch([task, navigate]);
            }
            Message::ToggleNavigation => self.nav_collapsed = !self.nav_collapsed,
            Message::PaneSplit => self.split_inspector(),
            Message::PaneResized(event) => self.panes.resize(event.ratio),
            Message::PaneMaximized(pane) => self.panes.maximize(pane),
            Message::PaneRestored => self.panes.restore(),
            Message::PaneClosed(pane) => self.close_pane(pane),
            Message::ToastDismissed(id) => {
                self.toasts.dismiss(id);
            }
            Message::ToastCleared => self.toasts.clear(),
            Message::ShortcutHelp => self.shortcut_help = !self.shortcut_help,
            Message::MailKey(command) if matches!(self.page, Page::Inbox | Page::Reader) => {
                let page = self.page;
                return crate::keymap::focus_guard()
                    .map(move |focused| Message::MailKeyChecked(page, command, focused));
            }
            Message::MailKeyChecked(page, command, false) if page == self.page => {
                use crate::keymap::Command;
                if command == Command::Help || self.shortcut_help && command == Command::Clear {
                    self.shortcut_help = !self.shortcut_help;
                } else if !self.shortcut_help {
                    let (task, page) = self.live.mail_key(page, command, &mut self.toasts);
                    let navigate = page.map_or_else(Task::none, |page| self.navigate(page));
                    return Task::batch([task, navigate]);
                }
            }
            Message::MailKey(_) | Message::MailKeyChecked(..) => {}
            Message::Tick(now) => {
                self.toasts.expire(now);
            }
            Message::Exit => return iced::exit(),
        }
        Task::none()
    }

    fn navigate(&mut self, page: Page) -> Task<Message> {
        let changed = self.page != page;
        if changed {
            self.shortcut_help = false;
        }
        self.page = page;
        self.live.mount(page, changed)
    }

    fn split_inspector(&mut self) {
        let Some(main) = self.panes.panes().first().copied() else {
            return;
        };

        if self
            .panes
            .open(pane_grid::Axis::Vertical, main, PaneId::Inspector)
            .is_none()
        {
            self.toasts.push(
                Severity::Info,
                "已经分栏",
                Some("最多两个面板；拖动分隔线可以调整宽度。".to_owned()),
            );
        }
    }

    fn close_pane(&mut self, pane: pane_grid::Pane) {
        if self.panes.len() < 2 {
            self.toasts.push(
                Severity::Warning,
                "至少保留一个面板",
                Some("主面板不能关闭。".to_owned()),
            );
            return;
        }

        self.panes.close(pane);
    }

    fn inspector_pane(&self) -> Option<pane_grid::Pane> {
        self.panes
            .panes()
            .into_iter()
            .find(|pane| self.panes.get(*pane) == Some(&PaneId::Inspector))
    }

    /// The Elm view function.
    pub fn view(&self) -> Element<'_, Message> {
        theme::select_for_render(self.live.resolved_theme());
        let content = column![self.topbar(), self.content()]
            .spacing(theme::tokens().shell_gap)
            .width(Length::Fill)
            .height(Length::Fill);

        let shell = row![self.navigation(), content]
            .spacing(theme::tokens().shell_gap)
            .height(Length::Fill);

        let toasts = container(toast::view(&self.toasts, Message::ToastDismissed))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(24)
            .align_x(iced::Right)
            .align_y(iced::Bottom);

        let layers = stack![container(shell).height(Length::Fill), toasts]
            .width(Length::Fill)
            .height(Length::Fill);

        container(layers)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(theme::tokens().shell_pad)
            .style(theme::shell_style)
            .into()
    }

    fn navigation(&self) -> Element<'_, Message> {
        let collapsed = self.nav_collapsed;
        let width = if collapsed {
            theme::tokens().rail_width
        } else {
            theme::tokens().sidebar_width
        };

        let mut nav = column![].spacing(4).width(Length::Fill);
        for page in Page::NAV {
            nav = nav.push(self.nav_item(page));
        }

        let mut more = column![].spacing(4).width(Length::Fill);
        for page in Page::MORE {
            more = more.push(self.nav_item(page));
        }

        let brand: Element<'_, Message> = if collapsed {
            text("邮")
                .size(theme::text_size(24.0))
                .color(theme::tokens().accent)
                .into()
        } else {
            column![
                text("邮件工作台")
                    .size(theme::text_size(17.0))
                    .color(theme::tokens().text),
                text("MailCollect")
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_faint),
            ]
            .spacing(2)
            .into()
        };

        let severity = if self.live.online() {
            Severity::Success
        } else {
            Severity::Warning
        };
        let status = container(
            text(if self.live.online() {
                "在线"
            } else {
                "离线"
            })
            .size(theme::text_size(12.0)),
        )
        .padding([4, 10])
        .style(move |t| theme::badge_style(severity, t));

        let mut sidebar = column![brand, self.divider()]
            .spacing(10)
            .width(Length::Fill);
        sidebar = sidebar.push(nav);
        if !collapsed {
            sidebar = sidebar.push(
                text("更多视图")
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_faint),
            );
        }
        sidebar = sidebar.push(more);
        sidebar = sidebar.push(space::vertical().height(Length::Fill));
        sidebar = sidebar.push(self.divider());
        sidebar = sidebar.push(
            row![
                status,
                text(concat!("mc-app ", env!("CARGO_PKG_VERSION")))
                    .size(theme::text_size(11.0))
                    .color(theme::tokens().text_faint)
            ]
            .spacing(8)
            .align_y(iced::Center),
        );

        if !self.toasts.is_empty() {
            sidebar = sidebar.push(
                row![
                    text(format!("{} 条提示", self.toasts.len()))
                        .size(theme::text_size(11.0))
                        .color(theme::tokens().text_faint),
                    space::horizontal(),
                    button(text("清除").size(theme::text_size(11.0)))
                        .padding([2, 8])
                        .on_press(Message::ToastCleared)
                        .style(theme::ghost_button),
                ]
                .spacing(6)
                .align_y(iced::Center),
            );
        }

        container(sidebar)
            .width(Length::Fixed(width))
            .height(Length::Fill)
            .padding(12)
            .style(theme::rail_style)
            .into()
    }

    fn nav_item(&self, page: Page) -> Element<'_, Message> {
        let active = self.page == page;
        let label = if self.nav_collapsed {
            page.glyph().to_owned()
        } else {
            format!("{}   {}", page.glyph(), page.title())
        };

        button(text(label).size(theme::text_size(14.0)))
            .width(Length::Fill)
            .padding([10, 12])
            .on_press(Message::Navigate(page))
            .style(move |t, status| theme::nav_item_style(active, t, status))
            .into()
    }

    fn divider(&self) -> Element<'_, Message> {
        container(text(""))
            .width(Length::Fill)
            .height(Length::Fixed(1.0))
            .style(theme::divider_style)
            .into()
    }

    fn topbar(&self) -> Element<'_, Message> {
        let toggle = if self.nav_collapsed { "›" } else { "‹" };
        let mut actions = row![].spacing(8).align_y(iced::Center);

        if self.panes.len() > 1 {
            actions = actions.push(
                button(text("合并面板").size(theme::text_size(13.0)))
                    .padding([8, 12])
                    .on_press(
                        self.inspector_pane()
                            .map(Message::PaneClosed)
                            .unwrap_or(Message::PaneSplit),
                    )
                    .style(theme::ghost_button),
            );
        } else {
            actions = actions.push(
                button(text("分栏").size(theme::text_size(13.0)))
                    .padding([8, 12])
                    .on_press(Message::PaneSplit)
                    .style(theme::ghost_button),
            );
        }

        if self.panes.len() > 1 {
            let main = self.panes.panes().first().copied();
            let maximized = self.panes.maximized().is_some();
            let (label, message) = match (maximized, main) {
                (true, _) => ("还原", Message::PaneRestored),
                (false, Some(main)) => ("最大化", Message::PaneMaximized(main)),
                (false, None) => ("最大化", Message::PaneSplit),
            };

            actions = actions.push(
                button(text(label).size(theme::text_size(13.0)))
                    .padding([8, 12])
                    .on_press(message)
                    .style(theme::ghost_button),
            );
        }

        actions = actions.push(
            button(text("刷新").size(theme::text_size(13.0)))
                .padding([8, 14])
                .on_press_maybe(self.live.can_request().then_some(Message::Refresh))
                .style(theme::primary_button),
        );

        if matches!(self.page, Page::Inbox | Page::Reader) {
            actions = actions.push(
                button("快捷键")
                    .style(theme::ghost_button)
                    .on_press(Message::ShortcutHelp),
            );
        }
        let titles = column![
            text(self.page.title())
                .size(theme::text_size(20.0))
                .color(theme::tokens().text),
            text(self.page.subtitle())
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted),
        ]
        .spacing(2);

        container(
            row![
                button(text(toggle).size(theme::text_size(16.0)))
                    .padding([6, 10])
                    .on_press(Message::ToggleNavigation)
                    .style(theme::ghost_button),
                titles,
                space::horizontal(),
                actions,
            ]
            .spacing(12)
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding([10, 16])
        .style(theme::topbar_style)
        .into()
    }

    fn content(&self) -> Element<'_, Message> {
        let mut body = column![]
            .spacing(12)
            .width(Length::Fill)
            .height(Length::Fill);

        if !self.live.online() {
            body = body.push(self.offline_banner());
        }

        let grid = self.panes.view(
            |_pane, state, _maximized| match *state {
                PaneId::Main => self.page_body(),
                PaneId::Inspector => self.inspector_body(),
            },
            Message::PaneResized,
        );

        body = body.push(grid);

        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn offline_banner(&self) -> Element<'_, Message> {
        let mut status = column![text(self.live.status()).size(theme::text_size(13.0))].spacing(4);
        if let Some(detail) = self.live.detail() {
            status = status.push(text(detail).size(theme::text_size(12.0)));
        }
        container(
            row![
                status,
                space::horizontal(),
                button(text("重试连接").size(theme::text_size(12.0)))
                    .padding([6, 12])
                    .on_press_maybe(self.live.can_retry().then_some(Message::RetryConnection))
                    .style(theme::ghost_button),
            ]
            .spacing(8)
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(|t| theme::badge_style(Severity::Warning, t))
        .into()
    }

    fn page_body(&self) -> Element<'_, Message> {
        let body = self.live.view(self.page).unwrap_or_else(|| {
            container(text("此视图暂不可用").color(theme::tokens().text_muted))
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(theme::card_style)
                .into()
        });
        if self.shortcut_help {
            column![crate::keymap::help(Message::ShortcutHelp), body]
                .spacing(8)
                .into()
        } else {
            body
        }
    }

    fn inspector_body(&self) -> Element<'_, Message> {
        let mut body = column![].spacing(10).align_x(iced::Center);

        body = body.push(text(self.glyph_for(PaneId::Inspector)).size(theme::text_size(28.0)));
        body = body.push(text("详情面板").size(theme::text_size(16.0)));
        body = body.push(
            text("选择一封邮件后，详情会显示在这里。拖动分隔线可调整宽度。")
                .size(theme::text_size(12.0))
                .color(theme::tokens().text_muted),
        );

        if let Some(pane) = self.inspector_pane() {
            body = body.push(
                button(text("关闭面板").size(theme::text_size(12.0)))
                    .padding([8, 12])
                    .on_press(Message::PaneClosed(pane))
                    .style(theme::ghost_button),
            );
        }

        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(24)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(theme::card_style)
            .into()
    }

    fn glyph_for(&self, pane: PaneId) -> &'static str {
        match pane {
            PaneId::Main => self.page.glyph(),
            PaneId::Inspector => "详",
        }
    }
}

fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

/// Starts the iced application with the CJK font and the shell's theme.
pub fn run() -> iced::Result {
    tracing::info!("mc-app starting");

    iced::application(McApp::boot, McApp::update, McApp::view)
        .title(McApp::title)
        .theme(McApp::theme)
        .subscription(McApp::subscription)
        .window_size(iced::Size::new(1440.0, 900.0))
        .resizable(true)
        .antialiasing(true)
        .default_font(fonts::cjk_font())
        .font(fonts::load_cjk_font())
        .run()
}

#[cfg(test)]
mod tests;
