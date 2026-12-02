//! Transient toast notifications.
//!
//! The shell uses a toast for every user-visible outcome that is not a page
//! change: "刷新请求已发送", "本地服务未连接", "主题已恢复默认". The queue owns
//! the lifetime (default 6s) and the capacity (4 visible), so a burst of
//! messages can never grow the window without bound; expiry is driven by the
//! shell's one-second subscription tick, not by a timer per toast.

use crate::theme::{self, Severity};
use crate::themes::render::text;
use iced::widget::{button, column, container, row};
use iced::{Element, Length};

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long a toast stays on screen by default.
pub const DEFAULT_TTL: Duration = Duration::from_secs(6);

/// How many toasts are visible at once; the oldest is dropped past this.
pub const MAX_VISIBLE: usize = 4;

/// One transient message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// Stable id used to dismiss it.
    pub id: u64,
    /// Semantic color and icon of the toast.
    pub severity: Severity,
    /// One-line heading.
    pub title: String,
    /// Optional second line with the detail.
    pub detail: Option<String>,
    /// The instant the toast disappears on its own.
    pub expires_at: Instant,
}

impl Toast {
    /// True when `now` is past the toast's lifetime.
    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }
}

/// The queue of live toasts.
#[derive(Debug)]
pub struct ToastQueue {
    toasts: VecDeque<Toast>,
    next_id: u64,
    ttl: Duration,
    max_visible: usize,
}

impl Default for ToastQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl ToastQueue {
    /// An empty queue with the default lifetime and capacity.
    pub fn new() -> Self {
        Self {
            toasts: VecDeque::new(),
            next_id: 1,
            ttl: DEFAULT_TTL,
            max_visible: MAX_VISIBLE,
        }
    }

    /// Queues a toast, returning its id.
    pub fn push(
        &mut self,
        severity: Severity,
        title: impl Into<String>,
        detail: Option<String>,
    ) -> u64 {
        self.push_at(Instant::now(), severity, title, detail)
    }

    /// Queues a toast at an explicit instant (deterministic for tests).
    pub fn push_at(
        &mut self,
        now: Instant,
        severity: Severity,
        title: impl Into<String>,
        detail: Option<String>,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;

        self.toasts.push_back(Toast {
            id,
            severity,
            title: title.into(),
            detail,
            expires_at: now + self.ttl,
        });

        while self.toasts.len() > self.max_visible {
            self.toasts.pop_front();
        }

        id
    }

    /// Removes one toast, returning whether it was there.
    pub fn dismiss(&mut self, id: u64) -> bool {
        let before = self.toasts.len();
        self.toasts.retain(|toast| toast.id != id);
        self.toasts.len() != before
    }

    /// Removes every expired toast, returning how many went away.
    pub fn expire(&mut self, now: Instant) -> usize {
        let before = self.toasts.len();
        self.toasts.retain(|toast| !toast.is_expired(now));
        before - self.toasts.len()
    }

    /// Removes every toast.
    pub fn clear(&mut self) {
        self.toasts.clear();
    }

    /// Number of live toasts.
    pub fn len(&self) -> usize {
        self.toasts.len()
    }

    /// True when no toast is visible.
    pub fn is_empty(&self) -> bool {
        self.toasts.is_empty()
    }

    /// Iterates oldest to newest.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Toast> {
        self.toasts.iter()
    }
}

/// Renders the live toasts as a bottom-right stack.
pub fn view<'a, Message: Clone + 'a>(
    queue: &'a ToastQueue,
    on_dismiss: impl Fn(u64) -> Message + 'a,
) -> Element<'a, Message> {
    let mut stack = column![].spacing(8.0).width(Length::Fixed(360.0));

    for toast in queue.iter().rev() {
        let mut body = column![
            text(toast.title.clone())
                .size(theme::text_size(14.0))
                .color(theme::tokens().text)
        ]
        .spacing(2.0)
        .width(Length::Fill);

        if let Some(detail) = &toast.detail {
            body = body.push(
                text(detail.clone())
                    .size(theme::text_size(12.0))
                    .color(theme::tokens().text_muted),
            );
        }

        let id = toast.id;
        let severity = toast.severity;
        let card = container(
            row![
                container(text(""))
                    .width(Length::Fixed(4.0))
                    .height(Length::Fixed(36.0))
                    .style(move |theme| theme::badge_style(severity, theme)),
                body,
                button(text("×").size(theme::text_size(16.0)))
                    .on_press(on_dismiss(id))
                    .padding([2, 8])
                    .style(theme::ghost_button),
            ]
            .spacing(10.0)
            .align_y(iced::Center),
        )
        .padding([10, 14])
        .width(Length::Fill)
        .style(move |theme| theme::toast_style(severity, theme));

        stack = stack.push(card);
    }

    stack.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(millis: u64) -> Instant {
        Instant::now() + Duration::from_millis(millis)
    }

    #[test]
    fn push_hands_out_increasing_ids() {
        let mut queue = ToastQueue::new();

        let first = queue.push(Severity::Info, "一", None);
        let second = queue.push(Severity::Success, "二", None);

        assert!(second > first);
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn expire_removes_only_the_toasts_past_their_ttl() {
        let mut queue = ToastQueue::new();
        let now = at(0);
        queue.push_at(now, Severity::Info, "旧", None);
        queue.push_at(now + Duration::from_secs(5), Severity::Warning, "新", None);

        assert_eq!(queue.expire(now + Duration::from_secs(6)), 1);
        assert_eq!(queue.len(), 1);
        assert_eq!(
            queue.iter().next().map(|toast| toast.title.as_str()),
            Some("新")
        );

        assert_eq!(queue.expire(now + Duration::from_secs(11)), 1);
        assert!(queue.is_empty());
    }

    #[test]
    fn dismiss_removes_exactly_one_toast() {
        let mut queue = ToastQueue::new();
        let first = queue.push(Severity::Info, "一", None);
        let second = queue.push(Severity::Info, "二", None);

        assert!(queue.dismiss(first));
        assert!(!queue.dismiss(first));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.iter().next().map(|toast| toast.id), Some(second));
    }

    #[test]
    fn capacity_drops_the_oldest_toast() {
        let mut queue = ToastQueue::new();

        for index in 0..MAX_VISIBLE + 1 {
            queue.push(Severity::Info, format!("提示 {index}"), None);
        }

        assert_eq!(queue.len(), MAX_VISIBLE);
        assert_eq!(
            queue.iter().next().map(|toast| toast.title.as_str()),
            Some("提示 1")
        );
    }

    #[test]
    fn detail_is_optional() {
        let mut queue = ToastQueue::new();
        queue.push(Severity::Danger, "失败", Some("连接被拒绝".to_owned()));

        let toast = queue.iter().next().expect("one toast");
        assert_eq!(toast.detail.as_deref(), Some("连接被拒绝"));
    }
}
