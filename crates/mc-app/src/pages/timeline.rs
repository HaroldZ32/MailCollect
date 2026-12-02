//! Timeline page — the self-drawn Gantt over the task list (AC-M1-17).
//!
//! There is no timeline endpoint: the page reads `GET /api/tasks` and hands the
//! rows to [`crate::components::gantt`], which owns the bar geometry, the
//! dependency arrows and the two drag gestures. Rescheduling is a
//! `PATCH /api/tasks/:id` with the due/window rule from the reference
//! implementation, and the returned task replaces the local row so the chart
//! never shows a move the server refused.
//!
//! Filters: the zoom level, whether candidate bars are included, and a rolling
//! date window (`from`/`to`, the contract's closed interval on
//! `COALESCE(dueAt, windowStart, createdAt)`). Candidates are drawn as outlined
//! bars so the page also answers "what is waiting for confirmation".
//!
//! Transport is [`crate::net::ApiClient`] only (C1): no store, no core, no
//! second transport.

#![allow(dead_code)] // staged DI: the shell integration lane consumes this page from app.rs.

use iced::widget::{button, checkbox, column, container, row, scrollable, space, text};
use iced::{Element, Length, Task};
use jiff::{SignedDuration, Timestamp};
use mc_shared::api::TaskListResponse;
use mc_shared::domain::Task as Todo;
use serde::Deserialize;

use crate::components::gantt::{self, Entry, Interaction, Zoom};
use crate::net::{ApiClient, NetError, path_segment};
use crate::theme::{self, Severity};

/* ---------------------------------- filters -------------------------------- */

/// The rolling date window of the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Span {
    /// Every task with a time.
    All,
    /// A week around today.
    Week,
    /// A month around today.
    Month,
}

impl Span {
    /// Every window, in toolbar order.
    pub const ALL: [Self; 3] = [Self::All, Self::Week, Self::Month];

    /// The CJK toolbar label.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Week => "近 7 天",
            Self::Month => "近 30 天",
        }
    }

    /// The `(from, to)` query parameters of this window.
    #[must_use]
    pub fn window(self, now: Timestamp) -> (Option<String>, Option<String>) {
        let span = match self {
            Self::All => return (None, None),
            Self::Week => SignedDuration::from_hours(7 * 24),
            Self::Month => SignedDuration::from_hours(30 * 24),
        };

        let stamp = |at: Timestamp| format!("{at:.0}");
        (Some(stamp(now - span)), Some(stamp(now + span)))
    }
}

/// The path of `GET /api/tasks` for the timeline.
#[must_use]
pub fn list_path(span: Span, now: Timestamp) -> String {
    let (from, to) = span.window(now);
    let mut path = String::from("/api/tasks?includeBroadcast=false");

    if let Some(from) = from {
        path.push_str("&from=");
        path.push_str(&from);
    }
    if let Some(to) = to {
        path.push_str("&to=");
        path.push_str(&to);
    }

    path
}

/* ---------------------------------- notices -------------------------------- */

/// The outcome line above the chart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Severity tint.
    pub severity: Severity,
    /// One-line CJK message.
    pub text: String,
}

/* -------------------------------- hand-offs -------------------------------- */

/// What the page asks the shell to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineEvent {
    /// Open the task list.
    OpenTasks,
    /// Open the mailbox.
    OpenMailbox,
}

/* --------------------------------- messages -------------------------------- */

/// The page reducer messages.
#[derive(Debug, Clone)]
pub enum Message {
    /// First mount / manual refresh.
    Load,
    /// Retry after a failure.
    Retry,
    /// `GET /api/tasks` settled.
    Loaded(u64, Result<Box<TaskListResponse>, NetError>),
    /// Switch the zoom level.
    ZoomSelected(Zoom),
    /// Switch the date window.
    SpanSelected(Span),
    /// Include or exclude candidate bars.
    ToggleCandidates,
    /// A chart gesture.
    Chart(Interaction),
    /// The scrollable chart's window and content offset changed.
    ChartScrolled(scrollable::Viewport),
    /// One `PATCH` settled.
    Updated {
        /// The task that was patched.
        task_id: String,
        /// The server's answer.
        result: Result<Box<TaskBody>, NetError>,
    },
    /// Dismiss the notice line.
    NoticeDismissed,
    /// Hand over to the task list.
    OpenTasks,
    /// Hand over to the mailbox.
    OpenMailbox,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskBody {
    task: Todo,
}

/* ----------------------------------- page ---------------------------------- */

struct PendingSchedule {
    task_id: String,
    start: Timestamp,
    end: Timestamp,
}

/// The timeline page state.
pub struct TimelinePage {
    client: Option<ApiClient>,
    loaded: bool,
    load_id: u64,
    load_handle: Option<iced::task::Handle>,
    busy: bool,
    zoom: Zoom,
    span: Span,
    include_candidates: bool,
    tasks: Vec<Todo>,
    rows: Vec<Entry>,
    viewport: Option<scrollable::Viewport>,
    pending_schedule: Option<PendingSchedule>,
    selected: Option<String>,
    notice: Option<Notice>,
    events: Vec<TimelineEvent>,
}

impl TimelinePage {
    /// A page for `client`, empty until [`Self::load`] settles.
    #[must_use]
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            loaded: false,
            load_id: 0,
            load_handle: None,
            busy: false,
            zoom: Zoom::Week,
            span: Span::All,
            include_candidates: false,
            tasks: Vec::new(),
            rows: Vec::new(),
            viewport: None,
            pending_schedule: None,
            selected: None,
            notice: None,
            events: Vec::new(),
        }
    }

    /// The active zoom level.
    #[must_use]
    pub fn zoom(&self) -> Zoom {
        self.zoom
    }

    /// The active date window.
    #[must_use]
    pub fn span(&self) -> Span {
        self.span
    }

    /// True when candidate bars are drawn.
    #[must_use]
    pub const fn include_candidates(&self) -> bool {
        self.include_candidates
    }

    /// The tasks of the last read.
    #[must_use]
    pub fn tasks(&self) -> &[Todo] {
        &self.tasks
    }

    /// The drawable rows of the current task list.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.rows
    }

    fn refresh_rows(&mut self) {
        self.rows = gantt::entries(&self.tasks, self.include_candidates);
        if let Some(schedule) = &self.pending_schedule
            && let Some(entry) = self
                .rows
                .iter_mut()
                .find(|entry| entry.task_id == schedule.task_id)
        {
            entry.start = schedule.start;
            entry.end = schedule.end;
            entry.due_at = entry.due_only.then_some(schedule.end);
        }
    }

    /// The bar the toolbar nudges, when one is selected.
    #[must_use]
    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// The outcome line, if any.
    #[must_use]
    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// Pops the next shell hand-off, if one is pending.
    pub fn next_event(&mut self) -> Option<TimelineEvent> {
        if self.events.is_empty() {
            None
        } else {
            Some(self.events.remove(0))
        }
    }

    /// Reads the list; the shell calls this on first mount.
    pub fn load(&mut self) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.load_id = self.load_id.wrapping_add(1);
        let id = self.load_id;
        let path = list_path(self.span, Timestamp::now());
        let (task, handle) = Task::perform(fetch(client, path), move |result| {
            Message::Loaded(id, result)
        })
        .abortable();
        if let Some(previous) = self.load_handle.replace(handle.abort_on_drop()) {
            previous.abort();
        }
        task
    }

    fn reload(&mut self) -> Task<Message> {
        self.loaded = false;
        self.busy = true;
        self.load()
    }

    /// The page reducer.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Load => {
                if self.loaded {
                    Task::none()
                } else {
                    self.busy = true;
                    self.load()
                }
            }
            Message::Retry => {
                self.busy = true;
                self.load()
            }
            Message::Loaded(id, result) => {
                if id != self.load_id {
                    return Task::none();
                }
                self.load_handle = None;
                self.loaded = true;
                self.busy = false;
                match result {
                    Ok(response) => {
                        let response = *response;
                        self.tasks = response.items;
                        self.refresh_rows();
                        self.notice = None;
                    }
                    Err(error) => {
                        self.notice = Some(Notice {
                            severity: Severity::Danger,
                            text: format!("读取时间线失败：{error}"),
                        });
                    }
                }
                Task::none()
            }
            Message::ZoomSelected(zoom) => {
                self.zoom = zoom;
                Task::none()
            }
            Message::SpanSelected(span) => {
                if self.span == span {
                    return Task::none();
                }
                self.span = span;
                self.reload()
            }
            Message::ToggleCandidates => {
                self.include_candidates = !self.include_candidates;
                self.refresh_rows();
                Task::none()
            }
            Message::Chart(Interaction::Select { task_id }) => {
                self.selected = Some(task_id);
                Task::none()
            }
            Message::Chart(interaction) => self.apply(interaction),
            Message::ChartScrolled(viewport) => {
                self.viewport = Some(viewport);
                Task::none()
            }
            Message::Updated { task_id, result } => {
                self.busy = false;
                self.pending_schedule = None;
                match result {
                    Ok(body) if body.task.id == task_id => {
                        let body = *body;
                        let title = truncate(&body.task.title, 16);
                        if let Some(row) = self.tasks.iter_mut().find(|row| row.id == body.task.id)
                        {
                            *row = body.task;
                        }
                        self.notice = Some(Notice {
                            severity: Severity::Success,
                            text: format!("「{title}」已改期"),
                        });
                    }
                    Ok(_) => {
                        self.notice = Some(Notice {
                            severity: Severity::Warning,
                            text: "服务器返回了另一条待办，已忽略这次改动".to_owned(),
                        });
                    }
                    Err(error) => {
                        self.notice = Some(Notice {
                            severity: Severity::Danger,
                            text: format!("改期失败：{error}"),
                        });
                    }
                }
                self.refresh_rows();
                Task::none()
            }
            Message::NoticeDismissed => {
                self.notice = None;
                Task::none()
            }
            Message::OpenTasks => {
                self.events.push(TimelineEvent::OpenTasks);
                Task::none()
            }
            Message::OpenMailbox => {
                self.events.push(TimelineEvent::OpenMailbox);
                Task::none()
            }
        }
    }

    fn apply(&mut self, interaction: Interaction) -> Task<Message> {
        if self.pending_schedule.is_some() {
            return Task::none();
        }
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        let task_id = match &interaction {
            Interaction::Select { .. } => return Task::none(),
            Interaction::Nudge { task_id, .. } | Interaction::Reschedule { task_id, .. } => task_id,
        };
        let Some(entry) = self.rows.iter().find(|entry| &entry.task_id == task_id) else {
            return Task::none();
        };
        let (task_id, start, end) = match interaction {
            Interaction::Select { .. } => return Task::none(),
            Interaction::Nudge {
                task_id,
                edge,
                minutes,
            } => {
                let (start, end) = gantt::reschedule(entry, edge, minutes as f32 / 60.0);
                (task_id, start, end)
            }
            Interaction::Reschedule {
                task_id,
                start,
                end,
            } => (task_id, start, end),
        };
        let input = gantt::patch(entry, start, end);
        self.busy = true;
        self.pending_schedule = Some(PendingSchedule {
            task_id: task_id.clone(),
            start,
            end,
        });
        self.refresh_rows();
        Task::perform(patch(client, task_id.clone(), input), move |result| {
            Message::Updated { task_id, result }
        })
    }

    /* ---------------------------------- view --------------------------------- */

    /// Renders the page.
    pub fn view(&self) -> Element<'_, Message> {
        let entries = &self.rows;
        let links = gantt::links(entries);
        let today = Timestamp::now();
        let mut body = column![]
            .spacing(10)
            .width(Length::Fill)
            .height(Length::Fill);
        body = body.push(self.toolbar());

        if entries.is_empty() {
            if let Some(notice) = &self.notice {
                body = body.push(self.notice_bar(notice));
            }
            body = body.push(self.empty_state());
            return container(body)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(4)
                .into();
        }

        body = body.push(
            text(format!(
                "{} 条时间条 · {} 条依赖",
                entries.len(),
                links.len()
            ))
            .size(11)
            .color(theme::tokens().text_faint),
        );

        let chart = gantt::chart(entries, self.zoom, today, self.viewport, Message::Chart);
        body = body.push(
            scrollable(chart)
                .height(Length::Fill)
                .width(Length::Fill)
                .on_scroll(Message::ChartScrolled),
        );
        // Keep the plot origin fixed while PATCH acknowledgements and SSE refreshes settle.
        body = body.push(match &self.notice {
            Some(notice) => self.notice_bar(notice),
            None => self.legend(),
        });

        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(4)
            .into()
    }

    fn toolbar(&self) -> Element<'_, Message> {
        let mut zooms = row![].spacing(4).align_y(iced::Center);
        for zoom in Zoom::ALL {
            let active = self.zoom == zoom;
            zooms = zooms.push(
                button(text(zoom.title()).size(12))
                    .padding([4, 10])
                    .on_press(Message::ZoomSelected(zoom))
                    .style(move |t, status| {
                        if active {
                            theme::nav_item_style(true, t, status)
                        } else {
                            theme::ghost_button(t, status)
                        }
                    }),
            );
        }

        let mut spans = row![].spacing(4).align_y(iced::Center);
        for span in Span::ALL {
            let active = self.span == span;
            spans = spans.push(
                button(text(span.title()).size(12))
                    .padding([4, 10])
                    .on_press(Message::SpanSelected(span))
                    .style(move |t, status| {
                        if active {
                            theme::nav_item_style(true, t, status)
                        } else {
                            theme::ghost_button(t, status)
                        }
                    }),
            );
        }

        container(
            column![
                row![
                    text("刻度").size(11).color(theme::tokens().text_faint),
                    zooms,
                    text("窗口").size(11).color(theme::tokens().text_faint),
                    spans,
                    space::horizontal(),
                    checkbox(self.include_candidates)
                        .label("含待确认")
                        .text_size(12)
                        .on_toggle(|_| Message::ToggleCandidates),
                    button(text("待办").size(12))
                        .padding([4, 10])
                        .on_press(Message::OpenTasks)
                        .style(theme::ghost_button),
                    button(text("刷新").size(12))
                        .padding([4, 12])
                        .on_press(Message::Retry)
                        .style(theme::primary_button),
                ]
                .spacing(8)
                .align_y(iced::Center),
                self.nudge_row(),
            ]
            .spacing(6),
        )
        .width(Length::Fill)
        .padding([8, 12])
        .style(theme::sunken_style)
        .into()
    }

    fn nudge_row(&self) -> Element<'_, Message> {
        let Some(task_id) = self.selected.clone() else {
            return text("点选一条时间条，然后用这里的按钮微调（每步 30 分钟）")
                .size(10)
                .color(theme::tokens().text_faint)
                .into();
        };

        let title = self
            .rows
            .iter()
            .find(|entry| entry.task_id == task_id)
            .map(|entry| truncate(&entry.title, 16))
            .unwrap_or_else(|| "已选待办".to_owned());

        let nudge = |edge: gantt::Edge, minutes: i64, label: &'static str| {
            button(text(label).size(11))
                .padding([2, 8])
                .on_press(Message::Chart(Interaction::Nudge {
                    task_id: task_id.clone(),
                    edge,
                    minutes,
                }))
                .style(theme::ghost_button)
        };

        row![
            text(format!("已选：{title}"))
                .size(11)
                .color(theme::tokens().text),
            nudge(gantt::Edge::Body, -30, "« 提前"),
            nudge(gantt::Edge::Body, 30, "推后 »"),
            nudge(gantt::Edge::End, -30, "− 缩短"),
            nudge(gantt::Edge::End, 30, "+ 延长"),
        ]
        .spacing(6)
        .align_y(iced::Center)
        .into()
    }

    fn legend(&self) -> Element<'_, Message> {
        let chip = |label: &'static str, severity: Severity| -> Element<'_, Message> {
            container(text(label).size(10))
                .padding([1, 7])
                .style(move |t| theme::badge_style(severity, t))
                .into()
        };

        container(
            row![
                chip("已确认", Severity::Success),
                chip("待确认", Severity::Info),
                chip("只有到期", Severity::Warning),
                text("拖动条体改期，拖动右端改时长；也可用工具栏微调")
                    .size(10)
                    .color(theme::tokens().text_faint),
            ]
            .spacing(6)
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding([4, 8])
        .into()
    }

    fn notice_bar(&self, notice: &Notice) -> Element<'_, Message> {
        let severity = notice.severity;
        container(
            row![
                text(notice.text.clone()).size(12),
                space::horizontal(),
                button(text("关闭").size(11))
                    .padding([1, 8])
                    .on_press(Message::NoticeDismissed)
                    .style(theme::ghost_button),
            ]
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding([6, 12])
        .style(move |t| theme::badge_style(severity, t))
        .into()
    }

    fn empty_state(&self) -> Element<'_, Message> {
        let hint = if self.busy {
            "正在读取时间线…".to_owned()
        } else if self.include_candidates {
            "这个窗口里还没有带时间的待办。抽取会先给出候选，确认后才排期。".to_owned()
        } else {
            "这个窗口里还没有已确认的待办。先到待办页确认，或打开「含待确认」看看候选。".to_owned()
        };

        container(
            column![
                text("线").size(34).color(theme::tokens().accent),
                text("时间线上还没有待办").size(16),
                text(hint).size(12).color(theme::tokens().text_muted),
                row![
                    button(text("打开待办").size(12))
                        .padding([6, 12])
                        .on_press(Message::OpenTasks)
                        .style(theme::primary_button),
                    button(text("刷新").size(12))
                        .padding([6, 12])
                        .on_press(Message::Retry)
                        .style(theme::ghost_button),
                    button(text("回到邮件").size(12))
                        .padding([6, 12])
                        .on_press(Message::OpenMailbox)
                        .style(theme::ghost_button),
                ]
                .spacing(8),
            ]
            .spacing(10)
            .align_x(iced::Center)
            .max_width(540),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .style(theme::card_style)
        .into()
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }

    let mut cut: String = text.chars().take(limit).collect();
    cut.push('…');
    cut
}

/* -------------------------------- requests -------------------------------- */

async fn fetch(client: ApiClient, path: String) -> Result<Box<TaskListResponse>, NetError> {
    client.get_json(&path).await.map(Box::new)
}

async fn patch(
    client: ApiClient,
    id: String,
    input: mc_shared::api::UpdateTaskInput,
) -> Result<Box<TaskBody>, NetError> {
    let path = format!("/api/tasks/{}", path_segment(&id));
    client.patch_json(&path, &input).await.map(Box::new)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_new_list_read_cancels_and_supersedes_the_previous_snapshot() {
        let client = ApiClient::new(crate::net::NetConfig::local()).expect("local test client");
        let mut page = TimelinePage::new(Some(client));
        let first = page.load();
        assert_eq!(first.units(), 1);
        let stale_id = page.load_id;
        let stale_handle = page.load_handle.clone().expect("first read handle");
        let second = page.load();
        assert_eq!(second.units(), 1);
        assert!(stale_handle.is_aborted());
        let _ = page.update(Message::Loaded(stale_id, Err(NetError::MissingToken)));
        assert!(page.notice.is_none());
        assert!(page.load_handle.is_some());
    }

    #[test]
    fn a_failed_schedule_restores_the_authoritative_range() {
        let client = ApiClient::new(crate::net::NetConfig::local()).expect("local test client");
        let mut page = TimelinePage::new(Some(client));
        let initial = now();
        let end = initial + SignedDuration::from_hours(2);
        page.tasks.push(task(
            "a",
            TaskStatus::Confirmed,
            Some(TaskTime {
                phrase: None,
                due_at: None,
                window_start: Some(initial.to_string()),
                window_end: Some(end.to_string()),
                timezone: "UTC".to_owned(),
                confidence: 0.9,
            }),
        ));
        page.refresh_rows();
        let start_after = initial + SignedDuration::from_hours(1);
        assert_eq!(
            page.update(Message::Chart(Interaction::Reschedule {
                task_id: "a".to_owned(),
                start: start_after,
                end: end + SignedDuration::from_hours(1),
            }))
            .units(),
            1
        );
        assert_eq!(page.entries()[0].start, start_after);
        let _ = page.update(Message::Updated {
            task_id: "a".to_owned(),
            result: Err(NetError::MissingToken),
        });
        assert_eq!(page.entries()[0].start, initial);
        assert_eq!(page.entries()[0].end, end);
        assert_eq!(
            page.notice().expect("failure notice").severity,
            Severity::Danger
        );
    }

    use super::*;
    use crate::components::gantt::{DUE_LEAD, Edge, parse_stamp};
    use mc_shared::domain::{BroadcastKind, TaskKind, TaskOwner, TaskStatus, TaskTime};

    fn now() -> Timestamp {
        parse_stamp("2026-11-12T08:00:00Z").expect("fixed clock")
    }

    fn task(id: &str, status: TaskStatus, time: Option<TaskTime>) -> Todo {
        Todo {
            id: id.to_owned(),
            user_id: "u1".to_owned(),
            title: format!("待办 {id}"),
            detail: None,
            owner: TaskOwner::Me,
            owner_name: None,
            kind: TaskKind::Window,
            status,
            origin: BroadcastKind::Personal,
            confidence: 0.8,
            evidence_quote: "请在周三前确认".to_owned(),
            source_email_id: "e1".to_owned(),
            thread_id: None,
            time,
            created_at: "2026-11-01T00:00:00Z".to_owned(),
            updated_at: "2026-11-01T00:00:00Z".to_owned(),
        }
    }

    fn window_task(id: &str, start: &str, end: &str) -> Todo {
        task(
            id,
            TaskStatus::Confirmed,
            Some(TaskTime {
                phrase: Some("周三到周五".to_owned()),
                due_at: None,
                window_start: Some(start.to_owned()),
                window_end: Some(end.to_owned()),
                timezone: "Asia/Shanghai".to_owned(),
                confidence: 0.8,
            }),
        )
    }

    #[test]
    fn the_span_window_becomes_from_and_to() {
        let (from, to) = Span::All.window(now());
        assert_eq!(from, None);
        assert_eq!(to, None);

        let (from, to) = Span::Week.window(now());
        assert_eq!(from.as_deref(), Some("2026-11-05T08:00:00Z"));
        assert_eq!(to.as_deref(), Some("2026-11-19T08:00:00Z"));

        let (from, _to) = Span::Month.window(now());
        assert_eq!(from.as_deref(), Some("2026-10-13T08:00:00Z"));
    }

    #[test]
    fn the_list_path_excludes_broadcast_tasks_and_carries_the_window() {
        assert_eq!(
            list_path(Span::All, now()),
            "/api/tasks?includeBroadcast=false"
        );
        assert_eq!(
            list_path(Span::Week, now()),
            "/api/tasks?includeBroadcast=false&from=2026-11-05T08:00:00Z&to=2026-11-19T08:00:00Z"
        );
    }

    #[test]
    fn only_confirmed_rows_are_drawn_until_candidates_are_switched_on() {
        let mut page = TimelinePage::new(None);
        page.tasks = vec![
            window_task("a", "2026-11-12T01:00:00Z", "2026-11-12T05:00:00Z"),
            task(
                "b",
                TaskStatus::Candidate,
                Some(TaskTime {
                    phrase: None,
                    due_at: Some("2026-11-13T10:00:00Z".to_owned()),
                    window_start: None,
                    window_end: None,
                    timezone: "Asia/Shanghai".to_owned(),
                    confidence: 0.4,
                }),
            ),
        ];

        page.refresh_rows();
        assert_eq!(page.entries().len(), 1);

        let _ = page.update(Message::ToggleCandidates);

        assert_eq!(page.entries().len(), 2);
        assert!(page.entries().iter().any(|entry| !entry.confirmed));
    }

    #[test]
    fn a_click_selects_the_bar_the_toolbar_nudges() {
        let mut page = TimelinePage::new(None);
        page.tasks = vec![window_task(
            "a",
            "2026-11-12T01:00:00Z",
            "2026-11-12T05:00:00Z",
        )];
        page.refresh_rows();

        let _ = page.update(Message::Chart(Interaction::Select {
            task_id: "a".to_owned(),
        }));

        assert_eq!(page.selected(), Some("a"));

        let input = gantt::nudge_patch(page.entries(), "a", Edge::Body, 30).expect("a nudge patch");
        assert_eq!(
            input.window_start,
            Some(Some("2026-11-12T01:30:00Z".to_owned()))
        );
    }

    #[test]
    fn a_due_only_task_moves_its_deadline_not_a_window() {
        let mut page = TimelinePage::new(None);
        page.tasks = vec![task(
            "a",
            TaskStatus::Confirmed,
            Some(TaskTime {
                phrase: Some("周五下班前".to_owned()),
                due_at: Some("2026-11-13T10:00:00Z".to_owned()),
                window_start: None,
                window_end: None,
                timezone: "Asia/Shanghai".to_owned(),
                confidence: 0.7,
            }),
        )];
        page.refresh_rows();
        let entry = page.entries()[0].clone();
        assert!(entry.due_only);
        assert_eq!(entry.duration(), DUE_LEAD);

        let input = gantt::nudge_patch(page.entries(), "a", Edge::End, 60).expect("a nudge patch");

        assert_eq!(input.due_at, Some(Some("2026-11-13T11:00:00Z".to_owned())));
        assert_eq!(input.window_start, Some(None));
        assert_eq!(input.window_end, Some(None));
    }

    #[test]
    fn zoom_and_span_changes_are_kept() {
        let mut page = TimelinePage::new(None);

        let _ = page.update(Message::ZoomSelected(Zoom::Day));
        assert_eq!(page.zoom(), Zoom::Day);

        let _ = page.update(Message::SpanSelected(Span::Month));
        assert_eq!(page.span(), Span::Month);

        let _ = page.update(Message::ToggleCandidates);
        assert!(page.include_candidates());
    }

    #[test]
    fn events_queue_for_the_shell() {
        let mut page = TimelinePage::new(None);

        let _ = page.update(Message::OpenTasks);
        let _ = page.update(Message::OpenMailbox);

        assert_eq!(page.next_event(), Some(TimelineEvent::OpenTasks));
        assert_eq!(page.next_event(), Some(TimelineEvent::OpenMailbox));
        assert_eq!(page.next_event(), None);
    }
}
