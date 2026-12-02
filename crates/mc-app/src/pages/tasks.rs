//! Tasks page — extracted TODOs, candidate review and status decisions
//! (AC-M1-17).
//!
//! The page is the review half of the extraction pipeline: `GET /api/tasks`
//! returns every task with per-status counts, candidates are confirmed or
//! dismissed one by one or in bulk, confirmed tasks are marked done, and the
//! toolbar hands over to the timeline. Broadcast reminders are grouped by the
//! email they came from so a mailing list produces one card instead of N rows,
//! matching the reference `TasksPage`.
//!
//! State lives here, transport goes through [`crate::net::ApiClient`] only:
//! no store, no core, no second transport (C1). Every decision is a `PATCH` or
//! a bulk `POST`, and the returned task replaces the local row, so the page
//! never shows a state the server did not accept.

#![allow(dead_code)] // staged DI: the shell integration lane consumes this page from app.rs.

use std::collections::{BTreeMap, BTreeSet};

use iced::widget::{button, checkbox, column, container, pick_list, row, scrollable, space, text};
use iced::{Element, Length, Task};
use mc_shared::api::{
    BulkDecision, BulkDecisionInput, CategoryListResponse, TaskCounts, UpdateTaskInput,
};
use mc_shared::domain::{BroadcastKind, Task as Todo, TaskOwner, TaskStatus};
use mc_shared::task_rules::TaggedTaskList;
use serde::Deserialize;

use super::rules::CategoryChoice;

use crate::components::gantt::{format_stamp, parse_stamp};
use crate::net::{ApiClient, NetError, path_segment};
use crate::theme::{self, Severity};

/* --------------------------------- filters --------------------------------- */

/// The status filters of the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Filter {
    /// Every task.
    All,
    /// Awaiting a decision.
    Candidate,
    /// Accepted TODOs.
    Confirmed,
    /// Completed.
    Done,
    /// Rejected.
    Dismissed,
}

impl Filter {
    /// Every filter, in toolbar order.
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Candidate,
        Self::Confirmed,
        Self::Done,
        Self::Dismissed,
    ];

    /// The CJK toolbar label.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Candidate => "待确认",
            Self::Confirmed => "已确认",
            Self::Done => "已完成",
            Self::Dismissed => "已忽略",
        }
    }

    /// The `status` query parameter this filter sends.
    #[must_use]
    pub const fn status(self) -> Option<TaskStatus> {
        match self {
            Self::All => None,
            Self::Candidate => Some(TaskStatus::Candidate),
            Self::Confirmed => Some(TaskStatus::Confirmed),
            Self::Done => Some(TaskStatus::Done),
            Self::Dismissed => Some(TaskStatus::Dismissed),
        }
    }

    /// True when the filter matches `task`.
    #[must_use]
    pub fn matches(self, task: &Todo) -> bool {
        match self.status() {
            Some(status) => task.status == status,
            None => true,
        }
    }
}

/// The path of `GET /api/tasks` for a filter and broadcast preference.
#[must_use]
pub fn list_path(filter: Filter, include_broadcast: bool) -> String {
    let mut path = String::from("/api/tasks");
    let mut separator = '?';

    if let Some(status) = filter.status() {
        path.push(separator);
        path.push_str("status=");
        path.push_str(status_wire(status));
        separator = '&';
    }

    if !include_broadcast {
        path.push(separator);
        path.push_str("includeBroadcast=false");
    }

    path
}

fn tagged_path(filter: Filter, include_broadcast: bool, categories: &BTreeSet<String>) -> String {
    let original = list_path(filter, include_broadcast);
    let mut path = original.replacen("/api/tasks", "/api/tasks/by-date-rule", 1);
    if !categories.is_empty() {
        path.push(if path.contains('?') { '&' } else { '?' });
        path.push_str("categoryIds=");
        path.push_str(
            &categories
                .iter()
                .map(|id| path_segment(id))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    path
}

fn status_wire(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Candidate => "candidate",
        TaskStatus::Confirmed => "confirmed",
        TaskStatus::Dismissed => "dismissed",
        TaskStatus::Done => "done",
    }
}

/* --------------------------------- notices --------------------------------- */

/// The outcome line above the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Severity tint.
    pub severity: Severity,
    /// One-line CJK message.
    pub text: String,
}

impl Notice {
    fn info(text: impl Into<String>) -> Self {
        Self {
            severity: Severity::Info,
            text: text.into(),
        }
    }

    fn success(text: impl Into<String>) -> Self {
        Self {
            severity: Severity::Success,
            text: text.into(),
        }
    }

    fn danger(text: impl Into<String>) -> Self {
        Self {
            severity: Severity::Danger,
            text: text.into(),
        }
    }
}

/* -------------------------------- hand-offs -------------------------------- */

/// What the page asks the shell to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TasksEvent {
    /// Open the timeline view.
    OpenTimeline,
    /// Open the mailbox (the source of every task).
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
    Loaded(u64, Result<Box<TaskListing>, NetError>),
    /// Toggle one task category filter.
    CategoryFilter(String),
    /// Clear the active category filters.
    ClearCategoryFilters,
    /// Switch the status filter.
    FilterSelected(Filter),
    /// Include or exclude broadcast-origin tasks.
    ToggleBroadcast,
    /// Toggle one row's selection.
    SelectToggled(String),
    /// Select every visible row.
    SelectAll,
    /// Clear the selection.
    ClearSelection,
    /// Accept one candidate.
    Confirm(String),
    /// Reject one candidate.
    Dismiss(String),
    /// Mark one task done.
    Done(String),
    /// Reopen one task.
    Reopen(String),
    /// Accept every selected task.
    BulkConfirm,
    /// Reject every selected task.
    BulkDismiss,
    /// Accept every pending reminder of one broadcast email.
    GroupConfirm(String),
    /// Reject every pending reminder of one broadcast email.
    GroupDismiss(String),
    /// One `PATCH` settled.
    Updated(Result<Box<TaskBody>, NetError>),
    /// One bulk `POST` settled.
    BulkUpdated(Result<Box<TasksBody>, NetError>),
    /// Dismiss the notice line.
    NoticeDismissed,
    /// Hand over to the timeline.
    OpenTimeline,
    /// Hand over to the mailbox.
    OpenMailbox,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskBody {
    task: Todo,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TasksBody {
    items: Vec<Todo>,
}

/* ----------------------------------- page ---------------------------------- */

/// The tasks page state.
pub struct TasksPage {
    client: Option<ApiClient>,
    loaded: bool,
    load_id: u64,
    load_handle: Option<iced::task::Handle>,
    busy: bool,
    filter: Filter,
    include_broadcast: bool,
    tasks: Vec<Todo>,
    tag_categories: Vec<CategoryChoice>,
    tag_filters: BTreeSet<String>,
    task_tags: BTreeMap<String, Vec<String>>,
    counts: TaskCounts,
    selection: BTreeSet<String>,
    notice: Option<Notice>,
    events: Vec<TasksEvent>,
}

impl TasksPage {
    /// A page for `client`, empty until [`Self::load`] settles.
    #[must_use]
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            loaded: false,
            load_id: 0,
            load_handle: None,
            busy: false,
            filter: Filter::All,
            include_broadcast: true,
            tasks: Vec::new(),
            tag_categories: Vec::new(),
            tag_filters: BTreeSet::new(),
            task_tags: BTreeMap::new(),
            counts: TaskCounts::default(),
            selection: BTreeSet::new(),
            notice: None,
            events: Vec::new(),
        }
    }

    /// The active filter.
    #[must_use]
    pub fn filter(&self) -> Filter {
        self.filter
    }

    /// True when broadcast-origin tasks are requested.
    #[must_use]
    pub const fn include_broadcast(&self) -> bool {
        self.include_broadcast
    }

    /// The tasks of the last read.
    #[must_use]
    pub fn tasks(&self) -> &[Todo] {
        &self.tasks
    }

    /// The library-wide counts of the last read.
    #[must_use]
    pub fn counts(&self) -> TaskCounts {
        self.counts
    }

    /// The current selection.
    #[must_use]
    pub fn selection(&self) -> &BTreeSet<String> {
        &self.selection
    }

    /// The outcome line, if any.
    #[must_use]
    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// True once a read has settled.
    #[must_use]
    pub const fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Pops the next shell hand-off, if one is pending.
    pub fn next_event(&mut self) -> Option<TasksEvent> {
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
        let path = tagged_path(self.filter, self.include_broadcast, &self.tag_filters);
        let (task, handle) = Task::perform(fetch(client, path), move |result| {
            Message::Loaded(id, result)
        })
        .abortable();
        if let Some(previous) = self.load_handle.replace(handle.abort_on_drop()) {
            previous.abort();
        }
        task
    }

    /// Reads the list again after a filter change.
    fn reload(&mut self) -> Task<Message> {
        self.loaded = false;
        self.busy = true;
        self.selection.clear();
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
                        let TaskListing {
                            tasks: response,
                            categories,
                        } = *response;
                        if let Some(categories) = categories {
                            self.tag_categories = categories
                                .items
                                .into_iter()
                                .map(|row| CategoryChoice {
                                    id: row.id,
                                    name: row.name,
                                })
                                .collect();
                            let previous = self.tag_filters.len();
                            self.tag_filters
                                .retain(|id| self.tag_categories.iter().any(|row| &row.id == id));
                            if previous != self.tag_filters.len() {
                                return self.reload();
                            }
                        }
                        self.task_tags.clear();
                        self.tasks = response
                            .items
                            .into_iter()
                            .map(|item| {
                                self.task_tags
                                    .insert(item.task.id.clone(), item.rule_category_ids);
                                item.task
                            })
                            .collect();
                        self.counts = response.counts;
                        self.notice = None;
                    }
                    Err(error) => {
                        self.tasks.clear();
                        self.notice = Some(Notice::danger(net_notice(&error)));
                    }
                }
                Task::none()
            }
            Message::CategoryFilter(id) => {
                if !self.tag_filters.remove(&id) {
                    self.tag_filters.insert(id);
                }
                self.reload()
            }
            Message::ClearCategoryFilters => {
                self.tag_filters.clear();
                self.reload()
            }
            Message::FilterSelected(filter) => {
                if self.filter == filter {
                    return Task::none();
                }
                self.filter = filter;
                self.reload()
            }
            Message::ToggleBroadcast => {
                self.include_broadcast = !self.include_broadcast;
                self.reload()
            }
            Message::SelectToggled(id) => {
                if self.selection.contains(&id) {
                    self.selection.remove(&id);
                } else {
                    self.selection.insert(id);
                }
                Task::none()
            }
            Message::SelectAll => {
                for task in &self.tasks {
                    self.selection.insert(task.id.clone());
                }
                Task::none()
            }
            Message::ClearSelection => {
                self.selection.clear();
                Task::none()
            }
            Message::Confirm(id) => self.patch_status(id, TaskStatus::Confirmed),
            Message::Dismiss(id) => self.patch_status(id, TaskStatus::Dismissed),
            Message::Done(id) => self.patch_status(id, TaskStatus::Done),
            Message::Reopen(id) => self.patch_status(id, TaskStatus::Confirmed),
            Message::BulkConfirm => self.bulk_selection(BulkDecision::Confirm),
            Message::BulkDismiss => self.bulk_selection(BulkDecision::Dismiss),
            Message::GroupConfirm(email) => self.group_decision(&email, BulkDecision::Confirm),
            Message::GroupDismiss(email) => self.group_decision(&email, BulkDecision::Dismiss),
            Message::Updated(result) => {
                self.busy = false;
                match result {
                    Ok(body) => {
                        let body = *body;
                        let previous = self
                            .tasks
                            .iter()
                            .find(|task| task.id == body.task.id)
                            .map(|task| task.status)
                            .unwrap_or(TaskStatus::Candidate);
                        self.selection.remove(&body.task.id);
                        self.counts =
                            recount_after_update(&self.counts, previous, body.task.status);
                        self.replace(body.task);
                        self.notice = Some(Notice::success("待办状态已更新"));
                    }
                    Err(error) => {
                        self.notice = Some(Notice::danger(net_notice(&error)));
                    }
                }
                Task::none()
            }
            Message::BulkUpdated(result) => {
                self.busy = false;
                match result {
                    Ok(body) => {
                        let body = *body;
                        let updated = body.items.len();
                        for task in body.items {
                            self.replace(task);
                        }
                        self.selection.clear();
                        let notice = format!("已批量处理 {updated} 项");
                        self.notice = Some(Notice::success(notice));
                        return self.load();
                    }
                    Err(error) => {
                        self.notice = Some(Notice::danger(net_notice(&error)));
                    }
                }
                Task::none()
            }
            Message::NoticeDismissed => {
                self.notice = None;
                Task::none()
            }
            Message::OpenTimeline => {
                self.events.push(TasksEvent::OpenTimeline);
                Task::none()
            }
            Message::OpenMailbox => {
                self.events.push(TasksEvent::OpenMailbox);
                Task::none()
            }
        }
    }

    fn replace(&mut self, task: Todo) {
        match self.tasks.iter_mut().find(|row| row.id == task.id) {
            Some(row) => *row = task,
            None => self.tasks.push(task),
        }
    }

    fn patch_status(&mut self, id: String, status: TaskStatus) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };

        self.busy = true;
        let input = UpdateTaskInput {
            status: Some(status),
            ..UpdateTaskInput::default()
        };
        Task::perform(patch(client, id, input), Message::Updated)
    }

    fn bulk_selection(&mut self, decision: BulkDecision) -> Task<Message> {
        if self.selection.is_empty() {
            self.notice = Some(Notice::info("先选择要处理的待办"));
            return Task::none();
        }

        let ids: Vec<String> = self.selection.iter().cloned().collect();
        self.bulk(ids, decision)
    }

    fn group_decision(&mut self, email_id: &str, decision: BulkDecision) -> Task<Message> {
        let ids: Vec<String> = self
            .tasks
            .iter()
            .filter(|task| task.source_email_id == email_id && task.status == TaskStatus::Candidate)
            .map(|task| task.id.clone())
            .collect();

        self.bulk(ids, decision)
    }

    fn bulk(&mut self, ids: Vec<String>, decision: BulkDecision) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        if ids.is_empty() {
            self.notice = Some(Notice::info("没有待处理的待办"));
            return Task::none();
        }

        self.busy = true;
        let input = BulkDecisionInput {
            ids,
            list_id: None,
            decision,
        };
        Task::perform(bulk(client, input), Message::BulkUpdated)
    }

    /* ---------------------------------- view --------------------------------- */

    /// Renders the page.
    pub fn view(&self) -> Element<'_, Message> {
        let mut body = column![]
            .spacing(12)
            .width(Length::Fill)
            .height(Length::Fill);

        body = body.push(self.toolbar());
        if !self.tag_categories.is_empty() {
            body = body.push(self.category_filters());
        }

        if let Some(notice) = &self.notice {
            body = body.push(self.notice_bar(notice));
        }

        if !self.selection.is_empty() {
            body = body.push(self.selection_bar());
        }

        if self.tasks.is_empty() {
            body = body.push(self.empty_state());
            return container(body)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(4)
                .into();
        }

        let mut list = column![].spacing(8).width(Length::Fill);

        let groups = self.broadcast_groups();
        if !groups.is_empty() {
            list = list.push(text("群发提醒").size(13).color(theme::tokens().text_muted));
            for group in groups {
                list = list.push(self.group_card(&group));
            }
        }

        let personal: Vec<&Todo> = self
            .tasks
            .iter()
            .filter(|task| task.origin != BroadcastKind::Broadcast)
            .collect();
        if !personal.is_empty() {
            list = list.push(text("我的待办").size(13).color(theme::tokens().text_muted));
            for task in personal {
                list = list.push(self.task_card(task));
            }
        }

        body = body.push(scrollable(list).height(Length::Fill).width(Length::Fill));

        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(4)
            .into()
    }

    fn toolbar(&self) -> Element<'_, Message> {
        let mut filters = row![].spacing(6).align_y(iced::Center);
        for filter in Filter::ALL {
            let active = self.filter == filter;
            let count = self.count_for(filter);
            let label = format!("{} {}", filter.title(), count);
            filters = filters.push(
                button(text(label).size(13))
                    .padding([6, 12])
                    .on_press(Message::FilterSelected(filter))
                    .style(move |t, status| {
                        if active {
                            theme::nav_item_style(true, t, status)
                        } else {
                            theme::ghost_button(t, status)
                        }
                    }),
            );
        }

        let broadcast = checkbox(self.include_broadcast)
            .label("含群发提醒")
            .text_size(12)
            .on_toggle(|_| Message::ToggleBroadcast);

        let actions = row![
            broadcast,
            space::horizontal(),
            button(text("时间线").size(13))
                .padding([6, 12])
                .on_press(Message::OpenTimeline)
                .style(theme::ghost_button),
            button(text("回到邮件").size(13))
                .padding([6, 12])
                .on_press(Message::OpenMailbox)
                .style(theme::ghost_button),
            button(text("刷新").size(13))
                .padding([6, 14])
                .on_press(Message::Retry)
                .style(theme::primary_button),
        ]
        .spacing(8)
        .align_y(iced::Center);

        container(
            column![
                filters,
                row![
                    text("先确认再抽取的待办都汇总在这里")
                        .size(11)
                        .color(theme::tokens().text_faint),
                    space::horizontal(),
                    if self.busy {
                        text("正在加载…").size(11).color(theme::tokens().text_faint)
                    } else {
                        text("").size(11)
                    },
                ]
                .align_y(iced::Center),
                actions,
            ]
            .spacing(8),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(theme::sunken_style)
        .into()
    }

    fn category_filters(&self) -> Element<'_, Message> {
        let active = self
            .tag_categories
            .iter()
            .filter(|row| self.tag_filters.contains(&row.id))
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>()
            .join("、");
        let mut line = row![
            pick_list(
                self.tag_categories.clone(),
                None::<CategoryChoice>,
                |category| Message::CategoryFilter(category.id)
            )
            .placeholder("按任务标签筛选")
        ]
        .spacing(8)
        .align_y(iced::Center);
        if !active.is_empty() {
            line = line
                .push(text(format!("任一标签：{active}")).size(12))
                .push(
                    button(text("清除标签筛选").size(12))
                        .on_press(Message::ClearCategoryFilters)
                        .style(theme::ghost_button),
                );
        }
        line.into()
    }

    fn task_tag_line(&self, id: &str) -> Element<'_, Message> {
        let Some(ids) = self.task_tags.get(id) else {
            return space::vertical().height(0).into();
        };
        let names = self
            .tag_categories
            .iter()
            .filter(|row| ids.contains(&row.id))
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>();
        if names.is_empty() {
            return space::vertical().height(0).into();
        }
        container(text(names.join(" · ")).size(11))
            .padding([3, 8])
            .style(|theme| theme::badge_style(Severity::Info, theme))
            .into()
    }

    fn count_for(&self, filter: Filter) -> u32 {
        match filter {
            Filter::All => {
                self.counts.candidate
                    + self.counts.confirmed
                    + self.counts.done
                    + self.counts.dismissed
            }
            Filter::Candidate => self.counts.candidate,
            Filter::Confirmed => self.counts.confirmed,
            Filter::Done => self.counts.done,
            Filter::Dismissed => self.counts.dismissed,
        }
    }

    fn notice_bar(&self, notice: &Notice) -> Element<'_, Message> {
        let severity = notice.severity;
        container(
            row![
                text(notice.text.clone()).size(12),
                space::horizontal(),
                button(text("关闭").size(11))
                    .padding([2, 8])
                    .on_press(Message::NoticeDismissed)
                    .style(theme::ghost_button),
            ]
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding([8, 12])
        .style(move |t| theme::badge_style(severity, t))
        .into()
    }

    fn selection_bar(&self) -> Element<'_, Message> {
        container(
            row![
                text(format!("已选 {} 项", self.selection.len())).size(12),
                space::horizontal(),
                button(text("批量确认").size(12))
                    .padding([4, 10])
                    .on_press(Message::BulkConfirm)
                    .style(theme::primary_button),
                button(text("批量忽略").size(12))
                    .padding([4, 10])
                    .on_press(Message::BulkDismiss)
                    .style(theme::ghost_button),
                button(text("全选").size(12))
                    .padding([4, 10])
                    .on_press(Message::SelectAll)
                    .style(theme::ghost_button),
                button(text("清除").size(12))
                    .padding([4, 10])
                    .on_press(Message::ClearSelection)
                    .style(theme::ghost_button),
            ]
            .spacing(8)
            .align_y(iced::Center),
        )
        .width(Length::Fill)
        .padding([8, 12])
        .style(|t| theme::badge_style(Severity::Info, t))
        .into()
    }

    fn task_card(&self, task: &Todo) -> Element<'_, Message> {
        let selected = self.selection.contains(&task.id);
        let mut actions = row![].spacing(6).align_y(iced::Center);

        actions = actions.push(
            button(text("确认").size(12))
                .padding([4, 10])
                .on_press(Message::Confirm(task.id.clone()))
                .style(theme::primary_button),
        );

        match task.status {
            TaskStatus::Candidate => {
                actions = actions.push(
                    button(text("忽略").size(12))
                        .padding([4, 10])
                        .on_press(Message::Dismiss(task.id.clone()))
                        .style(theme::ghost_button),
                );
            }
            TaskStatus::Confirmed => {
                actions = actions.push(
                    button(text("完成").size(12))
                        .padding([4, 10])
                        .on_press(Message::Done(task.id.clone()))
                        .style(theme::ghost_button),
                );
                actions = actions.push(
                    button(text("忽略").size(12))
                        .padding([4, 10])
                        .on_press(Message::Dismiss(task.id.clone()))
                        .style(theme::ghost_button),
                );
            }
            TaskStatus::Done | TaskStatus::Dismissed => {
                actions = actions.push(
                    button(text("重新打开").size(12))
                        .padding([4, 10])
                        .on_press(Message::Reopen(task.id.clone()))
                        .style(theme::ghost_button),
                );
            }
        }

        let mut meta = row![].spacing(8).align_y(iced::Center);
        meta = meta.push(self.status_chip(task.status));
        meta = meta.push(
            text(owner_title(task.owner))
                .size(11)
                .color(theme::tokens().text_faint),
        );
        if let Some(when) = time_label(task) {
            meta = meta.push(text(when).size(11).color(theme::tokens().text_muted));
        }
        if task.origin == BroadcastKind::Broadcast {
            meta = meta.push(text("群发").size(11).color(theme::tokens().text_faint));
        }

        let mut body = column![
            row![
                checkbox(selected).size(16).on_toggle({
                    let id = task.id.clone();
                    move |_| Message::SelectToggled(id.clone())
                }),
                text(task.title.clone())
                    .size(14)
                    .color(theme::tokens().text),
                space::horizontal(),
                actions,
            ]
            .spacing(10)
            .align_y(iced::Center),
            meta,
        ]
        .spacing(6)
        .width(Length::Fill);

        body = body.push(self.task_tag_line(&task.id));
        if !task.evidence_quote.is_empty() {
            body = body.push(
                text(format!("「{}」", truncate(&task.evidence_quote, 90)))
                    .size(11)
                    .color(theme::tokens().text_faint),
            );
        }

        container(body)
            .width(Length::Fill)
            .padding([10, 14])
            .style(theme::card_style)
            .into()
    }

    fn status_chip(&self, status: TaskStatus) -> Element<'_, Message> {
        let (severity, label) = match status {
            TaskStatus::Candidate => (Severity::Warning, "待确认"),
            TaskStatus::Confirmed => (Severity::Success, "已确认"),
            TaskStatus::Done => (Severity::Info, "已完成"),
            TaskStatus::Dismissed => (Severity::Danger, "已忽略"),
        };

        container(text(label).size(11))
            .padding([2, 8])
            .style(move |t| theme::badge_style(severity, t))
            .into()
    }

    fn broadcast_groups(&self) -> Vec<BroadcastGroup> {
        let mut groups: Vec<BroadcastGroup> = Vec::new();

        for task in &self.tasks {
            if task.status != TaskStatus::Candidate
                || task.origin != BroadcastKind::Broadcast
                || task.owner == TaskOwner::Other
            {
                continue;
            }

            match groups
                .iter_mut()
                .find(|group| group.email_id == task.source_email_id)
            {
                Some(group) => group.tasks.push(task.clone()),
                None => groups.push(BroadcastGroup {
                    email_id: task.source_email_id.clone(),
                    tasks: vec![task.clone()],
                }),
            }
        }

        groups.sort_by(|left, right| left.email_id.cmp(&right.email_id));
        groups
    }

    fn group_card(&self, group: &BroadcastGroup) -> Element<'_, Message> {
        let count = group.tasks.len();
        let evidence = group
            .tasks
            .first()
            .map(|task| truncate(&task.evidence_quote, 90))
            .unwrap_or_default();

        let mut rows = column![].spacing(4).width(Length::Fill);
        for task in &group.tasks {
            rows = rows.push(
                row![
                    text(format!("· {}", task.title))
                        .size(12)
                        .color(theme::tokens().text),
                    space::horizontal(),
                    self.task_tag_line(&task.id),
                    text(owner_title(task.owner))
                        .size(11)
                        .color(theme::tokens().text_faint),
                ]
                .align_y(iced::Center),
            );
        }

        let email_id = group.email_id.clone();
        let actions = row![
            button(text("整组确认").size(12))
                .padding([4, 10])
                .on_press(Message::GroupConfirm(email_id.clone()))
                .style(theme::primary_button),
            button(text("整组忽略").size(12))
                .padding([4, 10])
                .on_press(Message::GroupDismiss(email_id))
                .style(theme::ghost_button),
        ]
        .spacing(6);

        container(
            column![
                row![
                    text(format!("群发邮件 · {count} 项待确认"))
                        .size(13)
                        .color(theme::tokens().text),
                    space::horizontal(),
                    actions,
                ]
                .spacing(10)
                .align_y(iced::Center),
                text(format!("证据：「{evidence}」"))
                    .size(11)
                    .color(theme::tokens().text_faint),
                rows,
            ]
            .spacing(6)
            .width(Length::Fill),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(theme::card_style)
        .into()
    }

    fn empty_state(&self) -> Element<'_, Message> {
        let hint = if self.busy {
            "正在读取待办…".to_owned()
        } else {
            format!(
                "「{}」下还没有待办。抽取只会把点名给你的邮件变成待办；群发与不确定的等你确认。",
                self.filter.title()
            )
        };

        container(
            column![
                text("待").size(34).color(theme::tokens().accent),
                text("没有待办").size(17).color(theme::tokens().text),
                text(hint).size(12).color(theme::tokens().text_muted),
                row![
                    button(text("刷新").size(13))
                        .padding([6, 14])
                        .on_press(Message::Retry)
                        .style(theme::primary_button),
                    button(text("打开时间线").size(13))
                        .padding([6, 14])
                        .on_press(Message::OpenTimeline)
                        .style(theme::ghost_button),
                    button(text("回到邮件").size(13))
                        .padding([6, 14])
                        .on_press(Message::OpenMailbox)
                        .style(theme::ghost_button),
                ]
                .spacing(8),
            ]
            .spacing(10)
            .align_x(iced::Center)
            .max_width(520),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .style(theme::card_style)
        .into()
    }
}

/// One broadcast email's pending reminders.
#[derive(Debug, Clone, PartialEq)]
pub struct BroadcastGroup {
    /// The source email id.
    pub email_id: String,
    /// Candidate tasks extracted from it.
    pub tasks: Vec<Todo>,
}

/// The CJK label of a task owner.
#[must_use]
pub fn owner_title(owner: TaskOwner) -> &'static str {
    match owner {
        TaskOwner::Me => "点名给我",
        TaskOwner::Other => "点名给别人",
        TaskOwner::Unassigned => "未指定",
        TaskOwner::Everyone => "发给所有人",
    }
}

/// The resolved time of a task as a label, when it has one.
#[must_use]
pub fn time_label(task: &Todo) -> Option<String> {
    let time = task.time.as_ref()?;
    let phrase = time.phrase.as_deref().unwrap_or_default();

    let resolved = [
        time.due_at.as_deref().and_then(parse_stamp),
        time.window_start.as_deref().and_then(parse_stamp),
        time.window_end.as_deref().and_then(parse_stamp),
    ]
    .into_iter()
    .flatten()
    .next();

    match (phrase.is_empty(), resolved) {
        (true, Some(at)) => Some(format_stamp(at)),
        (false, Some(at)) => Some(format!("{phrase} · {}", format_stamp(at))),
        (false, None) => Some(phrase.to_owned()),
        (true, None) => None,
    }
}

/// Keeps `text` to `limit` characters, adding an ellipsis when cut.
#[must_use]
pub fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }

    let mut cut: String = text.chars().take(limit).collect();
    cut.push('…');
    cut
}

/// Adjusts the counts after one task moved `from` one status `to` another.
#[must_use]
pub fn recount_after_update(counts: &TaskCounts, from: TaskStatus, to: TaskStatus) -> TaskCounts {
    if from == to {
        return *counts;
    }

    let mut next = *counts;
    match from {
        TaskStatus::Candidate => next.candidate = next.candidate.saturating_sub(1),
        TaskStatus::Confirmed => next.confirmed = next.confirmed.saturating_sub(1),
        TaskStatus::Done => next.done = next.done.saturating_sub(1),
        TaskStatus::Dismissed => next.dismissed = next.dismissed.saturating_sub(1),
    }
    match to {
        TaskStatus::Candidate => next.candidate = next.candidate.saturating_add(1),
        TaskStatus::Confirmed => next.confirmed = next.confirmed.saturating_add(1),
        TaskStatus::Done => next.done = next.done.saturating_add(1),
        TaskStatus::Dismissed => next.dismissed = next.dismissed.saturating_add(1),
    }
    next
}

fn net_notice(error: &NetError) -> String {
    format!("读取待办失败：{error}")
}

/* -------------------------------- requests -------------------------------- */

#[derive(Debug, Clone)]
pub struct TaskListing {
    tasks: TaggedTaskList,
    categories: Option<CategoryListResponse>,
}

async fn fetch(client: ApiClient, path: String) -> Result<Box<TaskListing>, NetError> {
    let (tasks, categories) =
        tokio::join!(client.get_json(&path), client.get_json("/api/categories"));
    Ok(Box::new(TaskListing {
        tasks: tasks?,
        categories: categories.ok(),
    }))
}

async fn patch(
    client: ApiClient,
    id: String,
    input: UpdateTaskInput,
) -> Result<Box<TaskBody>, NetError> {
    let path = format!("/api/tasks/{}", path_segment(&id));
    client.patch_json(&path, &input).await.map(Box::new)
}

async fn bulk(client: ApiClient, input: BulkDecisionInput) -> Result<Box<TasksBody>, NetError> {
    client
        .post_json("/api/tasks/bulk", &input)
        .await
        .map(Box::new)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_new_list_read_cancels_and_supersedes_the_previous_snapshot() {
        let client = ApiClient::new(crate::net::NetConfig::local()).expect("local test client");
        let mut page = TasksPage::new(Some(client));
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

    use super::*;
    use mc_shared::domain::{TaskKind, TaskTime};

    fn task(id: &str, status: TaskStatus, origin: BroadcastKind, owner: TaskOwner) -> Todo {
        Todo {
            id: id.to_owned(),
            user_id: "u1".to_owned(),
            title: format!("待办 {id}"),
            detail: None,
            owner,
            owner_name: None,
            kind: TaskKind::Action,
            status,
            origin,
            confidence: 0.8,
            evidence_quote: "请在周五前确认预算".to_owned(),
            source_email_id: format!("e-{id}"),
            thread_id: None,
            time: Some(TaskTime {
                phrase: Some("周五前".to_owned()),
                due_at: Some("2026-11-06T10:00:00Z".to_owned()),
                window_start: None,
                window_end: None,
                timezone: "Asia/Shanghai".to_owned(),
                confidence: 0.7,
            }),
            created_at: "2026-11-01T00:00:00Z".to_owned(),
            updated_at: "2026-11-01T00:00:00Z".to_owned(),
        }
    }

    #[test]
    fn the_list_path_encodes_the_filter_and_the_broadcast_rule() {
        assert_eq!(list_path(Filter::All, true), "/api/tasks");
        assert_eq!(
            list_path(Filter::Candidate, true),
            "/api/tasks?status=candidate"
        );
        assert_eq!(
            list_path(Filter::All, false),
            "/api/tasks?includeBroadcast=false"
        );
        assert_eq!(
            list_path(Filter::Confirmed, false),
            "/api/tasks?status=confirmed&includeBroadcast=false"
        );
    }

    #[test]
    fn every_filter_maps_to_its_status() {
        for filter in Filter::ALL {
            if let Some(status) = filter.status() {
                let row = task("a", status, BroadcastKind::Personal, TaskOwner::Me);
                assert!(filter.matches(&row), "{filter:?} must match {status:?}");

                let other = task(
                    "b",
                    TaskStatus::Done,
                    BroadcastKind::Personal,
                    TaskOwner::Me,
                );
                if status != TaskStatus::Done {
                    assert!(!filter.matches(&other), "{filter:?} must not match done");
                }
            } else {
                for status in [
                    TaskStatus::Candidate,
                    TaskStatus::Confirmed,
                    TaskStatus::Done,
                    TaskStatus::Dismissed,
                ] {
                    let row = task("a", status, BroadcastKind::Personal, TaskOwner::Me);
                    assert!(filter.matches(&row), "all must match {status:?}");
                }
            }
        }
    }

    #[test]
    fn broadcast_candidates_are_grouped_per_email() {
        let mut page = TasksPage::new(None);
        page.tasks = vec![
            task(
                "a",
                TaskStatus::Candidate,
                BroadcastKind::Broadcast,
                TaskOwner::Me,
            ),
            task(
                "b",
                TaskStatus::Candidate,
                BroadcastKind::Broadcast,
                TaskOwner::Me,
            ),
            task(
                "c",
                TaskStatus::Candidate,
                BroadcastKind::Personal,
                TaskOwner::Me,
            ),
        ];
        page.tasks[1].source_email_id = page.tasks[0].source_email_id.clone();

        let groups = page.broadcast_groups();

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].tasks.len(), 2);
        assert_eq!(groups[0].email_id, page.tasks[0].source_email_id);
    }

    #[test]
    fn selecting_and_clearing_tracks_the_ids() {
        let mut page = TasksPage::new(None);
        page.tasks = vec![task(
            "a",
            TaskStatus::Candidate,
            BroadcastKind::Personal,
            TaskOwner::Me,
        )];

        let _ = page.update(Message::SelectToggled("a".to_owned()));
        assert!(page.selection().contains("a"));

        let _ = page.update(Message::ClearSelection);
        assert!(page.selection().is_empty());

        let _ = page.update(Message::SelectAll);
        assert!(page.selection().contains("a"));
    }

    #[test]
    fn an_updated_task_replaces_its_row_and_follows_the_filter() {
        let mut page = TasksPage::new(None);
        page.tasks = vec![task(
            "a",
            TaskStatus::Candidate,
            BroadcastKind::Personal,
            TaskOwner::Me,
        )];
        page.filter = Filter::Confirmed;

        let mut updated = page.tasks[0].clone();
        updated.status = TaskStatus::Confirmed;
        let _ = page.update(Message::Updated(Ok(Box::new(TaskBody { task: updated }))));

        assert_eq!(page.tasks()[0].status, TaskStatus::Confirmed);
        assert!(page.tasks().iter().all(|task| page.filter.matches(task)));
    }

    #[test]
    fn counts_move_between_statuses_on_a_successful_patch() {
        let counts = TaskCounts {
            candidate: 2,
            confirmed: 1,
            dismissed: 0,
            done: 0,
        };

        let next = recount_after_update(&counts, TaskStatus::Candidate, TaskStatus::Confirmed);
        assert_eq!(next.candidate, 1);
        assert_eq!(next.confirmed, 2);

        let same = recount_after_update(&counts, TaskStatus::Confirmed, TaskStatus::Confirmed);
        assert_eq!(same, counts);

        assert_eq!(counts.candidate, 2, "the input counts stay untouched");
    }

    #[test]
    fn the_time_label_prefers_the_phrase_and_the_resolved_instant() {
        let task = task(
            "a",
            TaskStatus::Confirmed,
            BroadcastKind::Personal,
            TaskOwner::Me,
        );
        let label = time_label(&task).expect("labelled");

        assert!(label.contains("周五前"));
        assert!(label.contains("11-06"));
    }

    #[test]
    fn truncate_keeps_short_text_and_cuts_long_text() {
        assert_eq!(truncate("短", 10), "短");
        assert_eq!(truncate("一二三四五", 3), "一二三…");
    }
}
