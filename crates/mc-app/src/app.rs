//! Root iced application shell (message, update, view).
//!
//! The Elm loop for the whole client: one [`Message`] enum, one [`McApp`]
//! state, one `update`, one `view`. Every page is a [`Page`] variant reached
//! through the same navigation message, and a page reports back to the shell
//! through [`PageAction`] — that is the seam the page lanes (mail, reader,
//! composer, settings, …) plug into without touching this file's layout.
//!
//! Layout is a navigation sidebar plus a pane grid (`SplitPane`): the main
//! pane shows the current page, the inspector pane opens on demand for detail
//! work. Everything is drawn from [`crate::theme`] tokens, every page renders a
//! non-blank empty/offline state, and toasts come from
//! [`crate::components::toast`].
//!
//! The shell talks to the local server only through `crate::net` (HTTP/SSE);
//! it has no database or `mc-core` access, which is what C1 requires.
//!
//! Environment variables used by the UI evidence harness (T87):
//!
//! * `MC_APP_PAGE=<page id>` — the page to open at startup,
//! * `MC_APP_OFFLINE=1` — start in the offline state,
//! * `MC_APP_DEMO=1` — fill the inbox with 10 000 synthetic rows so the
//!   virtualized list can be photographed,
//! * `MC_APP_EXIT_AFTER_MS=<n>` — exit with code 0 after `n` milliseconds.

use std::time::{Duration, Instant};

use crate::components::split_pane::SplitPane;
use crate::components::toast::{self, ToastQueue};
use crate::components::virtual_list::{VirtualListState, virtual_list};
use crate::fonts;
use crate::theme::{self, Severity};
use iced::widget::{
    button, column, container, mouse_area, pane_grid, row, scrollable, space, stack, text,
};
use iced::{Element, Length, Subscription, Task, Theme};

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
    pub const NAV: [Page; 6] = [
        Page::Inbox,
        Page::Tasks,
        Page::Timeline,
        Page::Rules,
        Page::Settings,
        Page::Onboarding,
    ];

    /// The secondary pages behind the "更多视图" group.
    pub const MORE: [Page; 8] = [
        Page::Search,
        Page::Addressbook,
        Page::Calendar,
        Page::Reader,
        Page::Composer,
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
            Page::Search => "全账号本地全文搜索，中文与英文都走同一索引",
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

    /// What the shell says while the page has no data yet.
    pub fn hint(self) -> &'static str {
        match self {
            Page::Inbox => "连接邮箱账号后，邮件会出现在这里。也可以在「设置」里先加一个账号。",
            Page::Tasks => "从邮件里抽取的任务会汇总在这里；确认真实的才入库。",
            Page::Timeline => "任务按时间铺开；拖拽改期、拖手柄改时长。",
            Page::Rules => "用条件树把邮件分到各个分类里；命中结果会实时重算。",
            Page::Settings => "档案、邮箱账号与 LLM 供应商都在这里配置，密钥不会明文回显。",
            Page::Onboarding => "三步向导：用户档案、邮箱账号、LLM 供应商，任一步都可以跳过。",
            Page::Reader => "从收件箱打开一封邮件，正文会在这里渲染。",
            Page::Composer => "写一封新邮件；收件人、附件与签名都在这里。",
            Page::Search => "输入关键词开始搜索；中文与英文都走同一套索引。",
            Page::Addressbook => "还没有联系人；收发邮件后会慢慢累积。",
            Page::Calendar => "还没有日程；从 ICS 导入或从会议邀请接受。",
            Page::KeyManager => "还没有密钥；导入 OpenPGP 或 S/MIME 私钥后在这里管理。",
            Page::Extensions => "还没有启用扩展；扩展跑在沙箱里，不直接访问网络。",
            Page::Print => "从阅读页发起打印或导出 PDF。",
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

/// What a page may tell the shell.
///
/// Page lanes keep their own message type internally and translate the
/// shell-level outcomes into this enum, so navigation, refresh and toasts have
/// exactly one implementation.
#[derive(Debug, Clone)]
pub enum PageAction {
    /// Switch to another page.
    Navigate(Page),
    /// Ask the shell to refresh data.
    Refresh,
    /// Surface an outcome as a toast.
    Notify {
        /// Severity of the toast.
        severity: Severity,
        /// One-line title.
        title: String,
        /// Optional detail line.
        detail: Option<String>,
    },
}

/// Everything the shell reacts to.
#[derive(Debug, Clone)]
pub enum Message {
    /// A page-originated action.
    Page(Page, PageAction),
    /// Collapse or expand the navigation sidebar.
    ToggleNavigation,
    /// Split the content area into main + inspector.
    PaneSplit,
    /// The divider moved.
    PaneResized(pane_grid::ResizeEvent),
    /// A pane was maximized.
    PaneMaximized(pane_grid::Pane),
    /// The maximized pane was restored.
    PaneRestored,
    /// A pane was closed.
    PaneClosed(pane_grid::Pane),
    /// The message list scrolled.
    ScrollList(scrollable::Viewport),
    /// The connection to the local server changed.
    Connectivity(bool),
    /// A toast was dismissed by the user.
    ToastDismissed(u64),
    /// Every toast was dismissed at once.
    ToastCleared,
    /// One-second heartbeat that expires toasts.
    Tick(Instant),
    /// Exit the application.
    Exit,
}

/// One synthetic message row for the virtualization evidence run.
#[derive(Debug, Clone)]
pub struct DemoRow {
    /// Zero-based position.
    pub index: usize,
    /// Displayed sender.
    pub from: String,
    /// Displayed subject.
    pub subject: String,
    /// Displayed preview line.
    pub preview: String,
    /// Unread dot.
    pub unread: bool,
    /// Star marker.
    pub starred: bool,
}

/// Fixed row height of the demo list, in pixels.
pub const DEMO_ROW_HEIGHT: f32 = 44.0;

/// How many synthetic rows the demo mode builds.
pub const DEMO_ROWS: usize = 10_000;

/// Rows kept above and below the demo window.
pub const DEMO_OVERSCAN: usize = 6;

/// The application state.
pub struct McApp {
    page: Page,
    panes: SplitPane<PaneId>,
    nav_collapsed: bool,
    online: bool,
    toasts: ToastQueue,
    list: VirtualListState,
    demo: Option<Vec<DemoRow>>,
    theme: Theme,
}

impl McApp {
    /// Builds the shell for `page`, with or without demo rows.
    pub fn new(page: Page, online: bool, demo: Option<Vec<DemoRow>>) -> Self {
        let panes = if page == Page::Reader {
            SplitPane::new(pane_grid::Axis::Vertical, PaneId::Main, PaneId::Inspector)
        } else {
            SplitPane::single(PaneId::Main)
        };

        Self {
            page,
            panes,
            nav_collapsed: false,
            online,
            toasts: ToastQueue::new(),
            list: VirtualListState::new(),
            demo,
            theme: theme::app_theme(),
        }
    }

    /// Boots from the environment (see the module docs).
    pub fn boot() -> (Self, Task<Message>) {
        let page = std::env::var("MC_APP_PAGE")
            .ok()
            .and_then(|value| Page::from_id(&value))
            .unwrap_or(Page::Inbox);
        let online = !env_flag("MC_APP_OFFLINE");
        let demo = env_flag("MC_APP_DEMO").then(build_demo_rows);

        let mut app = Self::new(page, online, demo);
        if !online {
            app.toasts.push(
                Severity::Warning,
                "离线模式",
                Some("本地服务未连接，界面显示空态而不是白屏。".to_owned()),
            );
        }

        let exit_task = std::env::var("MC_APP_EXIT_AFTER_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(|millis| {
                Task::perform(
                    async move { tokio::time::sleep(Duration::from_millis(millis)).await },
                    |()| Message::Exit,
                )
            })
            .unwrap_or_else(Task::none);

        (app, exit_task)
    }

    /// The window title.
    pub fn title(&self) -> String {
        format!("MailCollect — {}", self.page.title())
    }

    /// The application theme, built once at boot.
    pub fn theme(&self) -> Theme {
        self.theme.clone()
    }

    /// Shell subscriptions: the one-second toast heartbeat.
    ///
    /// The heartbeat only runs while a toast can still expire, so an idle
    /// window is not redrawn once a second for nothing.
    pub fn subscription(&self) -> Subscription<Message> {
        if self.toasts.is_empty() {
            Subscription::none()
        } else {
            iced::time::every(Duration::from_secs(1)).map(Message::Tick)
        }
    }

    /// The Elm update function.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Page(page, action) => self.handle_page_action(page, action),
            Message::ToggleNavigation => self.nav_collapsed = !self.nav_collapsed,
            Message::PaneSplit => self.split_inspector(),
            Message::PaneResized(event) => self.panes.resize(event.ratio),
            Message::PaneMaximized(pane) => self.panes.maximize(pane),
            Message::PaneRestored => self.panes.restore(),
            Message::PaneClosed(pane) => self.close_pane(pane),
            Message::ScrollList(viewport) => {
                self.list.scroll_to(viewport.absolute_offset().y);
            }
            Message::Connectivity(online) => self.set_online(online),
            Message::ToastDismissed(id) => {
                self.toasts.dismiss(id);
            }
            Message::ToastCleared => self.toasts.clear(),
            Message::Tick(now) => {
                self.toasts.expire(now);
            }
            Message::Exit => return iced::exit(),
        }

        Task::none()
    }

    fn handle_page_action(&mut self, page: Page, action: PageAction) {
        match action {
            PageAction::Navigate(page) => self.navigate(page),
            PageAction::Refresh => self.refresh(page),
            PageAction::Notify {
                severity,
                title,
                detail,
            } => {
                self.toasts.push(severity, title, detail);
            }
        }
    }

    fn navigate(&mut self, page: Page) {
        self.page = page;
        if page == Page::Inbox {
            self.list.reset();
        }
    }

    fn refresh(&mut self, page: Page) {
        if self.online {
            self.toasts.push(
                Severity::Info,
                "刷新请求已发送",
                Some(format!(
                    "「{}」的数据会在 HTTP/SSE 客户端接线后拉取。",
                    page.title()
                )),
            );
        } else {
            self.toasts.push(
                Severity::Danger,
                "无法刷新：本地服务未连接",
                Some("离线状态显示空态；启动 mc-server 后会自动恢复。".to_owned()),
            );
        }
    }

    fn set_online(&mut self, online: bool) {
        if self.online == online {
            return;
        }

        self.online = online;
        if online {
            self.toasts
                .push(Severity::Success, "已重新连接本地服务", None);
        } else {
            self.toasts.push(
                Severity::Warning,
                "本地服务已断开",
                Some("界面保留空态与重试入口。".to_owned()),
            );
        }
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
        let content = column![self.topbar(), self.content()]
            .spacing(theme::TOKENS.shell_gap)
            .width(Length::Fill)
            .height(Length::Fill);

        let shell = row![self.navigation(), content]
            .spacing(theme::TOKENS.shell_gap)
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
            .padding(theme::TOKENS.shell_pad)
            .style(theme::shell_style)
            .into()
    }

    fn navigation(&self) -> Element<'_, Message> {
        let collapsed = self.nav_collapsed;
        let width = if collapsed {
            theme::TOKENS.rail_width
        } else {
            theme::TOKENS.sidebar_width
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
            text("邮").size(24).color(theme::TOKENS.accent).into()
        } else {
            column![
                text("邮件工作台").size(17).color(theme::TOKENS.text),
                text("MailCollect").size(11).color(theme::TOKENS.text_faint),
            ]
            .spacing(2)
            .into()
        };

        let severity = if self.online {
            Severity::Success
        } else {
            Severity::Warning
        };
        let status = container(text(if self.online { "在线" } else { "离线" }).size(12))
            .padding([4, 10])
            .style(move |t| theme::badge_style(severity, t));

        let mut sidebar = column![brand, self.divider()]
            .spacing(10)
            .width(Length::Fill);
        sidebar = sidebar.push(nav);
        if !collapsed {
            sidebar = sidebar.push(text("更多视图").size(11).color(theme::TOKENS.text_faint));
        }
        sidebar = sidebar.push(more);
        sidebar = sidebar.push(space::vertical().height(Length::Fill));
        sidebar = sidebar.push(self.divider());
        sidebar = sidebar.push(
            row![
                status,
                text("mc-app 0.1.0")
                    .size(11)
                    .color(theme::TOKENS.text_faint)
            ]
            .spacing(8)
            .align_y(iced::Center),
        );

        if !self.toasts.is_empty() {
            sidebar = sidebar.push(
                row![
                    text(format!("{} 条提示", self.toasts.len()))
                        .size(11)
                        .color(theme::TOKENS.text_faint),
                    space::horizontal(),
                    button(text("清除").size(11))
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

        button(text(label).size(14))
            .width(Length::Fill)
            .padding([10, 12])
            .on_press(Message::Page(page, PageAction::Navigate(page)))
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
                button(text("合并面板").size(13))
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
                button(text("分栏").size(13))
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
                button(text(label).size(13))
                    .padding([8, 12])
                    .on_press(message)
                    .style(theme::ghost_button),
            );
        }

        actions = actions.push(
            button(text("刷新").size(13))
                .padding([8, 14])
                .on_press(Message::Page(self.page, PageAction::Refresh))
                .style(theme::primary_button),
        );

        let titles = column![
            text(self.page.title()).size(20).color(theme::TOKENS.text),
            text(self.page.subtitle())
                .size(12)
                .color(theme::TOKENS.text_muted),
        ]
        .spacing(2);

        container(
            row![
                button(text(toggle).size(16))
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

        if !self.online {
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
        container(
            row![
                text("离线模式 · 本地服务未连接").size(13),
                space::horizontal(),
                button(text("重试").size(12))
                    .padding([6, 12])
                    .on_press(Message::Connectivity(true))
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
        if self.page == Page::Inbox
            && let Some(rows) = self.demo.as_deref()
        {
            return self.demo_list(rows);
        }

        self.empty_state()
    }

    fn inspector_body(&self) -> Element<'_, Message> {
        let mut body = column![].spacing(10).align_x(iced::Center);

        body = body.push(text(self.glyph_for(PaneId::Inspector)).size(28));
        body = body.push(text("详情面板").size(16));
        body = body.push(
            text("选择一封邮件后，详情会显示在这里。拖动分隔线可调整宽度。")
                .size(12)
                .color(theme::TOKENS.text_muted),
        );

        if let Some(pane) = self.inspector_pane() {
            body = body.push(
                button(text("关闭面板").size(12))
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

    fn empty_state(&self) -> Element<'_, Message> {
        let hint = if self.online {
            self.page.hint()
        } else {
            "离线状态下不发起请求；恢复连接后会自动刷新。"
        };

        let body = column![
            text(self.page.glyph()).size(34).color(theme::TOKENS.accent),
            text(self.page.title()).size(18).color(theme::TOKENS.text),
            text(hint).size(13).color(theme::TOKENS.text_muted),
            row![
                button(text("刷新").size(13))
                    .padding([8, 14])
                    .on_press(Message::Page(self.page, PageAction::Refresh))
                    .style(theme::primary_button),
                button(text("打开设置").size(13))
                    .padding([8, 14])
                    .on_press(Message::Page(
                        self.page,
                        PageAction::Navigate(Page::Settings),
                    ))
                    .style(theme::ghost_button),
            ]
            .spacing(8),
        ]
        .spacing(10)
        .align_x(iced::Center)
        .max_width(460);

        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(32)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(theme::card_style)
            .into()
    }

    fn demo_list<'a>(&'a self, rows: &'a [DemoRow]) -> Element<'a, Message> {
        let first = (self.list.offset() / DEMO_ROW_HEIGHT).floor() as usize + 1;

        let header = container(
            row![
                text(format!("共 {DEMO_ROWS} 行 · 从第 {first} 行开始显示"))
                    .size(12)
                    .color(theme::TOKENS.text_muted),
                space::horizontal(),
                text("自绘虚拟列表 · 只构建可见行")
                    .size(11)
                    .color(theme::TOKENS.text_faint),
            ]
            .spacing(8)
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding([8, 12])
        .style(theme::sunken_style);

        let list = virtual_list(rows, &self.list, DEMO_ROW_HEIGHT, |index, row| {
            self.demo_row(index, row)
        })
        .overscan(DEMO_OVERSCAN)
        .on_scroll(Message::ScrollList)
        .empty(self.empty_state())
        .view();

        column![header, list]
            .spacing(8)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn demo_row(&self, index: usize, row: &DemoRow) -> Element<'_, Message> {
        let star = if row.starred { "★" } else { "☆" };
        let dot = if row.unread { "●" } else { " " };

        let card = container(
            row![
                text(star).size(14).color(theme::TOKENS.warning),
                text(dot).size(10).color(theme::TOKENS.accent),
                column![
                    row![
                        text(row.from.clone()).size(13).color(theme::TOKENS.text),
                        text("·").size(12).color(theme::TOKENS.text_faint),
                        text(row.subject.clone())
                            .size(13)
                            .color(theme::TOKENS.text_muted),
                    ]
                    .spacing(6),
                    text(row.preview.clone())
                        .size(11)
                        .color(theme::TOKENS.text_faint),
                ]
                .spacing(2)
                .width(Length::Fill),
                text(format!("#{}", row.index + 1))
                    .size(11)
                    .color(theme::TOKENS.text_faint),
            ]
            .spacing(10)
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .height(Length::Fixed(DEMO_ROW_HEIGHT))
        .padding([6, 12])
        .style(move |t| {
            if index.is_multiple_of(2) {
                theme::sunken_style(t)
            } else {
                container::Style {
                    text_color: Some(theme::TOKENS.text),
                    ..container::Style::default()
                }
            }
        });

        mouse_area(card)
            .on_press(Message::Page(
                Page::Inbox,
                PageAction::Notify {
                    severity: Severity::Info,
                    title: format!("示例邮件 #{}", row.index + 1),
                    detail: Some("阅读页接线后，点击会打开正文。".to_owned()),
                },
            ))
            .into()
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

fn build_demo_rows() -> Vec<DemoRow> {
    (0..DEMO_ROWS)
        .map(|index| DemoRow {
            index,
            from: format!("发件人 {}", index % 97),
            subject: format!(
                "示例邮件 #{} — 关于季度预算、排期与评审安排的说明",
                index + 1
            ),
            preview: format!(
                "这是一封用于虚拟化验证的示例邮件，正文不参与布局；第 {} 行的预览文字。",
                index + 1
            ),
            unread: index % 7 == 0,
            starred: index % 11 == 0,
        })
        .collect()
}

/// Starts the iced application with the CJK font and the shell's theme.
pub fn run() -> iced::Result {
    tracing::info!(font = %fonts::describe(), "mc-app starting");

    let font = fonts::load_cjk_font();
    let app = iced::application(McApp::boot, McApp::update, McApp::view)
        .title(McApp::title)
        .theme(McApp::theme)
        .subscription(McApp::subscription)
        .window_size(iced::Size::new(1440.0, 900.0))
        .resizable(true)
        .antialiasing(true)
        .default_font(fonts::cjk_font());

    match font {
        Some(bytes) => app.font(bytes).run(),
        None => app.run(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell() -> McApp {
        McApp::new(Page::Inbox, true, None)
    }

    #[test]
    fn every_page_has_a_stable_id_and_a_cjk_title() {
        for page in Page::ALL {
            assert_eq!(Page::from_id(page.id()), Some(page));
            assert!(!page.title().is_empty());
            assert!(
                page.title().chars().any(|ch| ch > '\u{4E00}'),
                "{} has no CJK label",
                page.id()
            );
            assert_eq!(page.glyph().chars().count(), 1);
        }
    }

    #[test]
    fn page_ids_are_unique_and_case_insensitive() {
        let mut ids: Vec<_> = Page::ALL.iter().map(|page| page.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), Page::ALL.len());

        assert_eq!(Page::from_id("INBOX"), Some(Page::Inbox));
        assert_eq!(Page::from_id("nope"), None);
    }

    #[test]
    fn navigation_covers_every_page_exactly_once() {
        let mut seen: Vec<Page> = Page::NAV.into_iter().chain(Page::MORE).collect();
        seen.sort_by_key(|page| page.id());
        seen.dedup();
        assert_eq!(seen.len(), Page::ALL.len());
    }

    #[test]
    fn navigate_switches_the_page_and_resets_the_list_offset() {
        let mut app = shell();
        app.list.scroll_to(120.0);
        assert_eq!(app.list.offset(), 120.0);

        let _ = app.update(Message::Page(
            Page::Inbox,
            PageAction::Navigate(Page::Tasks),
        ));
        assert_eq!(app.page, Page::Tasks);
        assert_eq!(app.list.offset(), 120.0);

        let _ = app.update(Message::Page(
            Page::Tasks,
            PageAction::Navigate(Page::Inbox),
        ));
        assert_eq!(app.page, Page::Inbox);
        assert_eq!(app.list.offset(), 0.0);
    }

    #[test]
    fn split_opens_the_inspector_once_and_a_second_split_toasts() {
        let mut app = shell();
        assert_eq!(app.panes.len(), 1);

        let _ = app.update(Message::PaneSplit);
        assert_eq!(app.panes.len(), 2);

        let _ = app.update(Message::PaneSplit);
        assert_eq!(app.panes.len(), 2);
        assert_eq!(app.toasts.len(), 1);
    }

    #[test]
    fn the_last_pane_cannot_be_closed() {
        let mut app = shell();
        let pane = app.panes.panes()[0];

        let _ = app.update(Message::PaneClosed(pane));

        assert_eq!(app.panes.len(), 1);
        assert_eq!(app.toasts.len(), 1);
    }

    #[test]
    fn refresh_reports_the_online_and_offline_paths() {
        let mut online = shell();
        let _ = online.update(Message::Page(Page::Inbox, PageAction::Refresh));
        assert_eq!(
            online.toasts.iter().next().map(|toast| toast.severity),
            Some(Severity::Info)
        );

        let mut offline = McApp::new(Page::Inbox, false, None);
        let _ = offline.update(Message::Page(Page::Inbox, PageAction::Refresh));
        assert_eq!(
            offline.toasts.iter().next().map(|toast| toast.severity),
            Some(Severity::Danger)
        );
    }

    #[test]
    fn connectivity_flips_the_offline_state_and_toasts_once() {
        let mut app = shell();

        let _ = app.update(Message::Connectivity(false));
        assert!(!app.online);
        assert_eq!(app.toasts.len(), 1);

        let _ = app.update(Message::Connectivity(false));
        assert_eq!(app.toasts.len(), 1);

        let _ = app.update(Message::Connectivity(true));
        assert!(app.online);
        assert_eq!(app.toasts.len(), 2);
    }

    #[test]
    fn the_tick_expires_old_toasts() {
        let mut app = shell();
        let _ = app.update(Message::Page(
            Page::Inbox,
            PageAction::Notify {
                severity: Severity::Info,
                title: "一".to_owned(),
                detail: None,
            },
        ));
        assert_eq!(app.toasts.len(), 1);

        let _ = app.update(Message::Tick(Instant::now() + Duration::from_secs(120)));

        assert!(app.toasts.is_empty());
    }

    #[test]
    fn demo_mode_builds_ten_thousand_rows() {
        let rows = build_demo_rows();

        assert_eq!(rows.len(), DEMO_ROWS);
        assert_eq!(rows[0].index, 0);
        assert!(rows[0].unread);
        assert!(!rows[1].unread);
    }

    #[test]
    fn the_title_carries_the_page_name() {
        let app = shell();
        assert!(app.title().contains(Page::Inbox.title()));
    }
}
